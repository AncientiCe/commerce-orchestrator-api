//! ACP `2026-04-17` checkout sessions and carts, shared by the REST binding
//! (`/api/v1/acp/checkout_sessions`, `/api/v1/acp/carts`) and the MCP binding
//! (`/api/v1/acp/mcp`).
//!
//! Request bodies are validated against the vendored ACP JSON Schemas
//! (`tests/fixtures/acp/2026-04-17/json-schema`), responses are the ACP
//! `CheckoutSession`, `CheckoutSessionWithOrder` and `Cart` objects, and every
//! failure is an ACP `Error` (`type`, `code`, `message`, `param`). ACP bodies
//! carry no merchant and no tenant: the tenant is the authenticated caller's,
//! and the merchant is `UCP_DEFAULT_MERCHANT_ID` (or, over MCP, an explicit
//! `meta.merchant_id`).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use orchestrator_api::{
    cancel_cart_command, cart_id_to_acp_cart_id, cart_id_to_acp_session_id, get_cart_command,
    negotiate_acp_version, parse_acp_cart_id, parse_acp_session_id, start_checkout_command,
    AcpVersionError, AuthContext, FacadeError, ACP_API_VERSION,
};
use orchestrator_core::contract::{
    AddItemPayload, AuthenticationResult, CartCommand, CartId, CartProjection, CartStatus,
    CheckoutRequest, CreateCartPayload, CustomerHint, PaymentAuthentication, PaymentIntent,
    RemoveItemPayload, TransactionResult, TransactionStatus, UpdateItemQtyPayload,
};
use orchestrator_runtime::{ReplayedResponse, ResponseReplayState, ResponseReplayStore};
use serde_json::{json, Map, Value};

use crate::auth::AuthContextExtractor;
use crate::error::ApiError;
use crate::state::AppState;

const CHECKOUT_SCHEMA: &str =
    include_str!("../../tests/fixtures/acp/2026-04-17/json-schema/schema.agentic_checkout.json");
const CART_SCHEMA: &str =
    include_str!("../../tests/fixtures/acp/2026-04-17/json-schema/schema.cart.json");
/// How the cart bundle points into the checkout bundle.
const CHECKOUT_REF_PREFIX: &str = "schema.agentic_checkout.json#/$defs/";
const LOCAL_REF_PREFIX: &str = "#/$defs/";

/// The `$defs` of the checkout bundle, which the OpenRPC file references.
pub(crate) static CHECKOUT_DEFS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let bundle: Value =
        serde_json::from_str(CHECKOUT_SCHEMA).expect("vendored ACP checkout schema is JSON");
    bundle["$defs"].as_object().cloned().expect("ACP $defs")
});

/// The checkout and cart bundles as one set of `$defs`.
static ALL_DEFS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let cart = CART_SCHEMA.replace(CHECKOUT_REF_PREFIX, LOCAL_REF_PREFIX);
    let cart: Value = serde_json::from_str(&cart).expect("vendored ACP cart schema is JSON");
    let mut defs = CHECKOUT_DEFS.clone();
    defs.extend(cart["$defs"].as_object().cloned().expect("ACP cart $defs"));
    defs
});

/// Request schemas the bindings validate bodies against.
const REQUEST_SCHEMAS: &[&str] = &[
    "CheckoutSessionCreateRequest",
    "CheckoutSessionUpdateRequest",
    "CheckoutSessionCompleteRequest",
    "CancelSessionRequest",
    "CartCreateRequest",
    "CartUpdateRequest",
];

static VALIDATORS: LazyLock<HashMap<&'static str, jsonschema::Validator>> = LazyLock::new(|| {
    REQUEST_SCHEMAS
        .iter()
        .map(|name| {
            let schema = json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$ref": format!("{LOCAL_REF_PREFIX}{name}"),
                "$defs": *ALL_DEFS,
            });
            let validator =
                jsonschema::validator_for(&schema).expect("ACP request schema compiles");
            (*name, validator)
        })
        .collect()
});

/// An ACP `Error` with the HTTP status the REST binding answers it with.
#[derive(Debug)]
pub(crate) struct AcpError {
    status: StatusCode,
    body: Value,
}

impl AcpError {
    pub(crate) fn new(
        status: StatusCode,
        kind: &str,
        code: &str,
        message: impl Into<String>,
        param: Option<&str>,
    ) -> Self {
        let mut body = json!({ "type": kind, "code": code, "message": message.into() });
        if let Some(param) = param {
            body["param"] = json!(param);
        }
        Self { status, body }
    }

    fn invalid(code: &str, message: impl Into<String>, param: Option<&str>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            code,
            message,
            param,
        )
    }

    /// The ACP error code; a metric label, never caller-controlled text.
    pub(crate) fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or("error")
    }

    pub(crate) fn message(&self) -> String {
        self.body["message"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    pub(crate) fn into_body(self) -> Value {
        self.body
    }

    /// Point `param` at the input that caused the error.
    pub(crate) fn with_param(mut self, param: &str) -> Self {
        self.body["param"] = json!(param);
        self
    }

    /// Re-root a body-validation `param` (`$.currency`) under `root`
    /// (`$.payload`), for bindings that wrap the body.
    pub(crate) fn nested_under(mut self, root: &str) -> Self {
        if self.code() == "invalid_payload" {
            if let Some(param) = self.body["param"].as_str() {
                self.body["param"] = json!(format!("{root}{}", &param[1..]));
            }
        }
        self
    }

    /// An orchestrator failure as an ACP error; `not_found` names the code a
    /// missing resource gets (`session_not_found`, or `not_found` for carts).
    fn from_api(error: ApiError, not_found: &str) -> Self {
        let (status, code, message) = error.parts();
        match (status, code.as_str()) {
            (StatusCode::NOT_FOUND, "ITEM_NOT_FOUND") => Self::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "not_found",
                message,
                None,
            ),
            (StatusCode::NOT_FOUND, _) => {
                let param = (not_found == "session_not_found").then_some("$.id");
                Self::new(status, "invalid_request", not_found, message, param)
            }
            (StatusCode::UNAUTHORIZED, _) => {
                Self::new(status, "invalid_request", "unauthorized", message, None)
            }
            (StatusCode::FORBIDDEN, _) => {
                Self::new(status, "invalid_request", "forbidden", message, None)
            }
            (StatusCode::CONFLICT, "CHECKOUT_COMPLETED") => Self::new(
                status,
                "invalid_request",
                "checkout_session_completed",
                message,
                Some("$.id"),
            ),
            (StatusCode::CONFLICT, "CART_CANCELED") => Self::new(
                status,
                "invalid_request",
                "checkout_session_canceled",
                message,
                Some("$.id"),
            ),
            (StatusCode::CONFLICT, _) => idempotency_conflict(),
            (_, "PAYMENT_ERROR") => Self::new(
                StatusCode::PAYMENT_REQUIRED,
                "processing_error",
                "payment_declined",
                message,
                None,
            ),
            (StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS, _) => Self::new(
                status,
                "service_unavailable",
                "service_unavailable",
                message,
                None,
            ),
            (status, code) if status.is_client_error() => Self::new(
                status,
                "invalid_request",
                &code.to_ascii_lowercase(),
                message,
                None,
            ),
            _ => Self::new(status, "processing_error", "internal_error", message, None),
        }
    }
}

impl From<AcpVersionError> for AcpError {
    fn from(error: AcpVersionError) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            body: error.to_json(),
        }
    }
}

impl IntoResponse for AcpError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

fn idempotency_conflict() -> AcpError {
    AcpError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
        "idempotency_conflict",
        "Idempotency key reused with a different checkout session",
        None,
    )
}

fn session_error(error: ApiError) -> AcpError {
    AcpError::from_api(error, "session_not_found")
}

fn cart_error(error: ApiError) -> AcpError {
    AcpError::from_api(error, "not_found")
}

/// Check `body` against the ACP request schema `schema`. The first violation
/// becomes an `invalid_payload` error whose `param` is a JSONPath from `$`.
fn validate(schema: &str, body: &Value) -> Result<(), AcpError> {
    let Some(validator) = VALIDATORS.get(schema) else {
        return Ok(());
    };
    let Some(error) = validator.iter_errors(body).next() else {
        return Ok(());
    };
    let mut param = String::from("$");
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
    Err(AcpError::invalid(
        "invalid_payload",
        format!("body does not match ACP {schema}: {error}"),
        Some(&param),
    ))
}

/// The merchant of a new session or cart: `explicit`, else the deployment's
/// default merchant. ACP bodies have no merchant field.
fn merchant(state: &AppState, explicit: Option<&str>) -> Result<String, AcpError> {
    explicit
        .map(str::to_string)
        .or_else(|| state.default_merchant_id.clone())
        .ok_or_else(|| {
            AcpError::invalid(
                "merchant_required",
                "no merchant: configure UCP_DEFAULT_MERCHANT_ID",
                None,
            )
        })
}

/// ACP `Item`s carry no quantity: each entry is one unit. Quantities per item
/// id, in first-seen order.
fn item_quantities(items: &Value) -> Vec<(String, u32)> {
    let mut quantities: Vec<(String, u32)> = Vec::new();
    for id in items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str())
    {
        match quantities.iter_mut().find(|(item_id, _)| item_id == id) {
            Some((_, quantity)) => *quantity += 1,
            None => quantities.push((id.to_string(), 1)),
        }
    }
    quantities
}

async fn dispatch(
    state: &AppState,
    auth: &AuthContext,
    command: CartCommand,
    cart_id: Option<CartId>,
) -> Result<CartProjection, ApiError> {
    Ok(state
        .facade
        .dispatch_cart_command_for_tenant(&auth.tenant_id, command, cart_id)
        .await?)
}

async fn load(
    state: &AppState,
    auth: &AuthContext,
    cart_id: CartId,
) -> Result<CartProjection, ApiError> {
    dispatch(state, auth, get_cart_command(cart_id), None).await
}

async fn new_cart(
    state: &AppState,
    auth: &AuthContext,
    merchant_id: String,
    currency: String,
    items: Vec<(String, u32)>,
) -> Result<CartProjection, ApiError> {
    let create = CartCommand::CreateCart(CreateCartPayload {
        merchant_id,
        currency,
        tenant_id: None,
    });
    let mut projection = dispatch(state, auth, create, None).await?;
    let cart_id = projection.cart_id;
    for (item_id, quantity) in items {
        let add = CartCommand::AddItem(AddItemPayload { item_id, quantity });
        projection = dispatch(state, auth, add, Some(cart_id)).await?;
    }
    Ok(projection)
}

/// Make the cart hold exactly `desired` (item id, quantity).
async fn replace_items(
    state: &AppState,
    auth: &AuthContext,
    current: CartProjection,
    desired: Vec<(String, u32)>,
) -> Result<CartProjection, ApiError> {
    let cart_id = current.cart_id;
    let mut projection = current.clone();
    let mut kept: Vec<String> = Vec::new();
    for line in &current.lines {
        let wanted = desired.iter().find(|(id, _)| *id == line.item_id);
        let command = match wanted {
            Some((item_id, quantity)) if !kept.contains(item_id) => {
                kept.push(item_id.clone());
                if *quantity == line.quantity {
                    continue;
                }
                CartCommand::UpdateItemQty(UpdateItemQtyPayload {
                    line_id: line.line_id.clone(),
                    quantity: *quantity,
                })
            }
            _ => CartCommand::RemoveItem(RemoveItemPayload {
                line_id: line.line_id.clone(),
            }),
        };
        projection = dispatch(state, auth, command, Some(cart_id)).await?;
    }
    for (item_id, quantity) in desired {
        if !kept.contains(&item_id) {
            let add = CartCommand::AddItem(AddItemPayload { item_id, quantity });
            projection = dispatch(state, auth, add, Some(cart_id)).await?;
        }
    }
    Ok(projection)
}

fn session_id(id: &str) -> Result<CartId, AcpError> {
    parse_acp_session_id(id).map_err(|_| {
        AcpError::new(
            StatusCode::NOT_FOUND,
            "invalid_request",
            "session_not_found",
            format!("Checkout session {id} not found"),
            Some("$.id"),
        )
    })
}

fn cart_not_found(id: &str) -> AcpError {
    AcpError::new(
        StatusCode::NOT_FOUND,
        "invalid_request",
        "not_found",
        format!("Cart {id} not found"),
        None,
    )
}

// --- checkout sessions ------------------------------------------------------

/// ACP Create Checkout Session.
pub(crate) async fn run_acp_create_session(
    state: &AppState,
    auth: &AuthContext,
    explicit_merchant: Option<&str>,
    body: &Value,
) -> Result<Value, AcpError> {
    validate("CheckoutSessionCreateRequest", body)?;
    let merchant_id = merchant(state, explicit_merchant)?;
    let currency = body["currency"].as_str().unwrap_or_default().to_string();
    let projection = new_cart(
        state,
        auth,
        merchant_id,
        currency,
        item_quantities(&body["line_items"]),
    )
    .await
    .map_err(session_error)?;
    orchestrator_observability::incr("acp_checkout_session_create_total");
    Ok(acp_session(&projection))
}

/// ACP Retrieve Checkout Session.
pub(crate) async fn run_acp_get_session(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
) -> Result<Value, AcpError> {
    let cart_id = session_id(id)?;
    let projection = load(state, auth, cart_id).await.map_err(session_error)?;
    orchestrator_observability::incr("acp_checkout_session_get_total");
    let mut session = acp_session(&projection);
    let outcome = state
        .facade
        .checkout_outcome(&auth.tenant_id, &cart_id)
        .await
        .map_err(|e| session_error(e.into()))?;
    if let Some(outcome) = outcome {
        show_outcome(state, id, &mut session, &outcome).await?;
    } else if let Some(order_id) = &projection.order_id {
        let order = state
            .facade
            .get_order(order_id)
            .await
            .map_err(|e| session_error(e.into()))?;
        if let Some(order) = order {
            session["order"] = json!({
                "id": order.order_id,
                "checkout_session_id": id,
                "permalink_url": absolute_url(&state.discovery_base_url, &order.permalink_url),
            });
        }
    }
    Ok(session)
}

/// Show where a session's checkout stands on its `CheckoutSession`:
/// `authentication_required` with `authentication_metadata` and a
/// `requires_3ds` message while paused for 3DS2, `completed` with the order
/// once paid, and a `payment_declined` message when payment failed.
async fn show_outcome(
    state: &AppState,
    id: &str,
    session: &mut Value,
    outcome: &TransactionResult,
) -> Result<(), AcpError> {
    match (outcome.status, outcome.authentication.as_deref()) {
        (TransactionStatus::AuthenticationRequired, Some(authentication)) => {
            show_authentication_required(session, authentication);
        }
        (TransactionStatus::Completed, _) => {
            if let Some(order) = session_order(state, id, outcome).await? {
                session["status"] = json!("completed");
                session["order"] = order;
            }
        }
        (status, _) => {
            session["messages"] = json!([message_error(
                "payment_declined",
                &format!("checkout ended {status:?}"),
            )]);
        }
    }
    Ok(())
}

fn message_error(code: &str, content: &str) -> Value {
    json!({ "type": "error", "code": code, "content_type": "plain", "content": content })
}

fn show_authentication_required(session: &mut Value, authentication: &PaymentAuthentication) {
    session["status"] = json!("authentication_required");
    if let (Some(acquirer), Some(directory_server)) = (
        authentication.acquirer_details.as_ref(),
        authentication.directory_server.as_deref(),
    ) {
        session["authentication_metadata"] = json!({
            "acquirer_details": acquirer,
            "directory_server": directory_server,
        });
    }
    session["messages"] = json!([message_error(
        "requires_3ds",
        "Authenticate the buyer with 3DS2 through delegate authentication, then complete again with authentication_result",
    )]);
}

/// The ACP `order` of a completed checkout.
async fn session_order(
    state: &AppState,
    id: &str,
    outcome: &TransactionResult,
) -> Result<Option<Value>, AcpError> {
    let Some(order_id) = &outcome.order_id else {
        return Ok(None);
    };
    let order = state
        .facade
        .get_order(order_id)
        .await
        .map_err(|e| session_error(e.into()))?;
    Ok(order.map(|order| {
        json!({
            "id": order.order_id,
            "checkout_session_id": id,
            "permalink_url": absolute_url(&state.discovery_base_url, &order.permalink_url),
        })
    }))
}

/// An ACP `AuthenticationResult` (already schema-checked) as the domain result.
fn authentication_result(value: &Value) -> Result<AuthenticationResult, AcpError> {
    let details = &value["outcome_details"];
    let text = |field: &str| details[field].as_str().map(str::to_string);
    Ok(AuthenticationResult {
        outcome: serde_json::from_value(value["outcome"].clone()).map_err(|_| {
            AcpError::invalid(
                "invalid_payload",
                "authentication_result.outcome is not an ACP outcome",
                Some("$.authentication_result.outcome"),
            )
        })?,
        electronic_commerce_indicator: text("electronic_commerce_indicator"),
        three_ds_cryptogram: text("three_ds_cryptogram"),
        transaction_id: text("transaction_id"),
        version: text("version"),
    })
}

/// ACP Update Checkout Session: `line_items`, when sent, replace the items.
pub(crate) async fn run_acp_update_session(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
    body: &Value,
) -> Result<Value, AcpError> {
    validate("CheckoutSessionUpdateRequest", body)?;
    let current = load(state, auth, session_id(id)?)
        .await
        .map_err(session_error)?;
    let projection = match body.get("line_items") {
        Some(items) => replace_items(state, auth, current, item_quantities(items))
            .await
            .map_err(session_error)?,
        None => current,
    };
    orchestrator_observability::incr("acp_checkout_session_update_total");
    Ok(acp_session(&projection))
}

/// ACP Complete Checkout Session: pay the session's total with
/// `payment_data`, keyed by `idempotency_key` so a retry replays the first
/// outcome; a key spent on another session is a conflict.
pub(crate) async fn run_acp_complete_session(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
    idempotency_key: String,
    body: &Value,
) -> Result<Value, AcpError> {
    validate("CheckoutSessionCompleteRequest", body)?;
    let payment = &body["payment_data"];
    let token = payment["instrument"]["credential"]["token"]
        .as_str()
        .ok_or_else(|| {
            AcpError::invalid(
                "unsupported_payment_method",
                "payment_data needs handler_id and instrument.credential.token; purchase orders are not supported",
                Some("$.payment_data"),
            )
        })?
        .to_string();
    let cart_id = session_id(id)?;
    if let Some(result) = body.get("authentication_result") {
        // Delegate authentication finished: resume the paused checkout with it.
        let result = authentication_result(result)?;
        let outcome = state
            .facade
            .submit_authentication_result(&auth.tenant_id, &cart_id, result)
            .await
            .map_err(|error| match error {
                FacadeError::NoPendingAuthentication => AcpError::new(
                    StatusCode::CONFLICT,
                    "invalid_request",
                    "authentication_not_pending",
                    format!("Checkout session {id} is not waiting for 3DS authentication"),
                    Some("$.authentication_result"),
                ),
                error => session_error(error.into()),
            })?;
        orchestrator_observability::incr("acp_checkout_session_authentication_result_total");
        let projection = load(state, auth, cart_id).await.map_err(session_error)?;
        return complete_outcome(state, id, cart_id, &projection, &outcome).await;
    }
    let mut projection = load(state, auth, cart_id).await.map_err(session_error)?;
    if projection.status == CartStatus::Draft {
        projection = dispatch(
            state,
            auth,
            start_checkout_command(cart_id, projection.version),
            Some(cart_id),
        )
        .await
        .map_err(session_error)?;
    }
    let buyer = &body["buyer"];
    let full_name = buyer["full_name"].as_str().map(str::to_string).or_else(|| {
        let name = [buyer["first_name"].as_str(), buyer["last_name"].as_str()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        (!name.is_empty()).then_some(name)
    });
    let request = CheckoutRequest {
        tenant_id: auth.tenant_id.clone(),
        merchant_id: projection.merchant_id.clone(),
        cart_id,
        cart_version: projection.version,
        currency: projection.currency.clone(),
        customer: buyer.is_object().then(|| CustomerHint {
            email: buyer["email"].as_str().map(str::to_string),
            full_name,
        }),
        location: None,
        payment_intent: PaymentIntent {
            amount_minor: projection.total_minor,
            token_or_reference: token,
            ap2_consent_proof: None,
            payment_handler_id: payment["handler_id"].as_str().map(str::to_string),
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
        .map_err(|e| session_error(e.into()))?;
    complete_outcome(state, id, cart_id, &projection, &result).await
}

/// The answer to Complete Checkout Session for a checkout `result`: the
/// session with its order, the session asking for 3DS2 authentication, or a
/// `payment_declined` error. A key spent on another session is a conflict.
async fn complete_outcome(
    state: &AppState,
    id: &str,
    cart_id: CartId,
    projection: &CartProjection,
    result: &TransactionResult,
) -> Result<Value, AcpError> {
    let order = match &result.order_id {
        Some(order_id) => state
            .facade
            .get_order(order_id)
            .await
            .map_err(|e| session_error(e.into()))?,
        None => None,
    };
    if order
        .as_ref()
        .is_some_and(|order| order.checkout_id != cart_id)
    {
        orchestrator_observability::incr("acp_idempotency_conflict_total");
        return Err(idempotency_conflict());
    }
    match (result.status, order, result.authentication.as_deref()) {
        (TransactionStatus::Completed, Some(order), _) => {
            orchestrator_observability::incr("acp_checkout_session_complete_total");
            let mut session = acp_session(projection);
            session["status"] = json!("completed");
            session["order"] = json!({
                "id": order.order_id,
                "checkout_session_id": id,
                "permalink_url": absolute_url(&state.discovery_base_url, &order.permalink_url),
            });
            Ok(session)
        }
        (TransactionStatus::AuthenticationRequired, _, Some(authentication)) => {
            orchestrator_observability::incr("acp_checkout_session_authentication_required_total");
            let mut session = acp_session(projection);
            show_authentication_required(&mut session, authentication);
            Ok(session)
        }
        (status, _, _) => Err(AcpError::new(
            StatusCode::PAYMENT_REQUIRED,
            "processing_error",
            "payment_declined",
            format!("checkout ended {status:?}"),
            None,
        )),
    }
}

/// ACP Cancel Checkout Session. A canceled session cannot be canceled again
/// (`405`, as ACP specifies).
pub(crate) async fn run_acp_cancel_session(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
    body: Option<&Value>,
) -> Result<Value, AcpError> {
    if let Some(body) = body {
        validate("CancelSessionRequest", body)?;
    }
    let cart_id = session_id(id)?;
    let current = load(state, auth, cart_id).await.map_err(session_error)?;
    if matches!(
        current.status,
        CartStatus::Cancelled | CartStatus::Completed
    ) {
        return Err(AcpError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "invalid_request",
            "session_not_cancelable",
            format!("Checkout session {id} is already canceled or completed"),
            Some("$.id"),
        ));
    }
    let projection = dispatch(state, auth, cancel_cart_command(cart_id), None)
        .await
        .map_err(session_error)?;
    orchestrator_observability::incr("acp_checkout_session_cancel_total");
    Ok(acp_session(&projection))
}

// --- carts --------------------------------------------------------------------

/// Currency of a new ACP cart: carts are priced in `UCP_CATALOG_CURRENCY`, as
/// ACP lets the seller choose it and the request carries none.
fn cart_currency(state: &AppState) -> Result<String, AcpError> {
    state.catalog_currency.clone().ok_or_else(|| {
        AcpError::invalid(
            "currency_required",
            "no cart currency: configure UCP_CATALOG_CURRENCY",
            None,
        )
    })
}

/// A cart of the caller that is not canceled; anything else is not found.
async fn live_cart(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
) -> Result<CartProjection, AcpError> {
    let cart_id = parse_acp_cart_id(id).map_err(|_| cart_not_found(id))?;
    let projection = load(state, auth, cart_id).await.map_err(cart_error)?;
    if projection.status == CartStatus::Cancelled {
        return Err(cart_not_found(id));
    }
    Ok(projection)
}

async fn run_acp_create_cart(
    state: &AppState,
    auth: &AuthContext,
    body: &Value,
) -> Result<Value, AcpError> {
    validate("CartCreateRequest", body)?;
    let merchant_id = merchant(state, None)?;
    let currency = cart_currency(state)?;
    let projection = new_cart(
        state,
        auth,
        merchant_id,
        currency,
        item_quantities(&body["line_items"]),
    )
    .await
    .map_err(cart_error)?;
    orchestrator_observability::incr("acp_cart_create_total");
    Ok(acp_cart(&projection))
}

async fn run_acp_get_cart(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
) -> Result<Value, AcpError> {
    let projection = live_cart(state, auth, id).await?;
    orchestrator_observability::incr("acp_cart_get_total");
    Ok(acp_cart(&projection))
}

async fn run_acp_update_cart(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
    body: &Value,
) -> Result<Value, AcpError> {
    validate("CartUpdateRequest", body)?;
    let current = live_cart(state, auth, id).await?;
    let projection = replace_items(state, auth, current, item_quantities(&body["line_items"]))
        .await
        .map_err(cart_error)?;
    orchestrator_observability::incr("acp_cart_update_total");
    Ok(acp_cart(&projection))
}

async fn run_acp_cancel_cart(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
) -> Result<Value, AcpError> {
    let current = live_cart(state, auth, id).await?;
    let projection = dispatch(state, auth, cancel_cart_command(current.cart_id), None)
        .await
        .map_err(cart_error)?;
    orchestrator_observability::incr("acp_cart_cancel_total");
    Ok(acp_cart(&projection))
}

// --- response bodies ----------------------------------------------------------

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

fn line_items(projection: &CartProjection) -> Vec<Value> {
    projection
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
        .collect()
}

fn totals(projection: &CartProjection) -> Vec<Value> {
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
    totals
}

/// A cart as an ACP `2026-04-17` `CheckoutSession`. A session with items can
/// be paid for (completing starts checkout), one without cannot.
pub(crate) fn acp_session(projection: &CartProjection) -> Value {
    let status = match projection.status {
        CartStatus::Cancelled => "canceled",
        CartStatus::Completed => "completed",
        _ if projection.lines.is_empty() => "not_ready_for_payment",
        _ => "ready_for_payment",
    };
    json!({
        "id": cart_id_to_acp_session_id(projection.cart_id),
        "protocol": { "version": ACP_API_VERSION },
        "capabilities": {},
        "status": status,
        "currency": projection.currency,
        "line_items": line_items(projection),
        "fulfillment_options": [],
        "totals": totals(projection),
        "messages": [],
        "links": [],
    })
}

/// A cart as an ACP `2026-04-17` `Cart`.
fn acp_cart(projection: &CartProjection) -> Value {
    json!({
        "id": cart_id_to_acp_cart_id(projection.cart_id),
        "currency": projection.currency,
        "line_items": line_items(projection),
        "totals": totals(projection),
    })
}

// --- REST binding -----------------------------------------------------------------

const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const IDEMPOTENT_REPLAYED: HeaderName = HeaderName::from_static("idempotent-replayed");

/// How long a response stays replayable under its `Idempotency-Key`.
const REPLAY_TTL_SECONDS: i64 = 24 * 60 * 60;
/// What a retry that finds its key still in flight is told to wait.
const IN_FLIGHT_RETRY_AFTER_SECONDS: u32 = 1;

/// What a REST operation needs besides its own inputs.
struct Rest {
    operation: &'static str,
    /// For an operation that takes `Idempotency-Key` (every POST, and the
    /// cart PUT): the request, as a retry under the same key must repeat it.
    keyed: Option<String>,
    success: StatusCode,
}

/// The request an `Idempotency-Key` is spent on: the resource in the path and
/// the body, as a SHA-256 of `id` and the body's canonical JSON (raw bytes
/// when it is not JSON), so key order and whitespace do not count.
fn fingerprint(id: &str, body: &Bytes) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    hasher.update([0x1f]);
    match serde_json::from_slice::<Value>(body) {
        Ok(json) => hasher.update(json.to_string().as_bytes()),
        Err(_) => hasher.update(body),
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A finished REST operation: the status, the body, and whether it is a
/// stored response replayed for a retried `Idempotency-Key`.
struct Answer {
    status: StatusCode,
    body: Value,
    replayed: bool,
}

fn key_reused() -> AcpError {
    AcpError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
        "idempotency_conflict",
        "Idempotency-Key has already been used with a different request",
        None,
    )
}

fn key_in_flight() -> AcpError {
    AcpError::new(
        StatusCode::CONFLICT,
        "invalid_request",
        "idempotency_in_flight",
        "A request with this Idempotency-Key is currently being processed",
        None,
    )
}

fn replay_store_error(error: orchestrator_runtime::StoreError) -> AcpError {
    tracing::error!(error = %error, "idempotency replay store failed");
    AcpError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "service_unavailable",
        "Idempotency-Key could not be checked; retry the request",
        None,
    )
}

/// Run `run` once per `Idempotency-Key`: the key is claimed for this caller
/// and operation, a success is stored and replayed to retries with the same
/// request, a failure releases the key, the same key with another request is
/// `422 idempotency_conflict`, and one still running is `409
/// idempotency_in_flight`. A session waiting on 3DS2 is not stored, so a
/// retry of its complete reads where the checkout stands now.
async fn run_once<Fut>(
    store: &dyn ResponseReplayStore,
    spec: &Rest,
    tenant_id: &str,
    key: &str,
    fingerprint: &str,
    run: Fut,
) -> Result<Answer, AcpError>
where
    Fut: Future<Output = Result<Value, AcpError>>,
{
    let replay_key = format!(
        "acp-rest\u{1f}{tenant_id}\u{1f}{}\u{1f}{key}",
        spec.operation
    );
    let expires_at = jiff::Timestamp::now().as_second() + REPLAY_TTL_SECONDS;
    let held = store
        .claim(&replay_key, fingerprint, expires_at)
        .await
        .map_err(replay_store_error)?;
    match held {
        Some(
            ResponseReplayState::InFlight { fingerprint: first }
            | ResponseReplayState::Completed {
                fingerprint: first, ..
            },
        ) if first != fingerprint => {
            orchestrator_observability::incr("acp_rest_idempotency_conflict_total");
            Err(key_reused())
        }
        Some(ResponseReplayState::InFlight { .. }) => {
            orchestrator_observability::incr("acp_rest_idempotency_in_flight_total");
            Err(key_in_flight())
        }
        Some(ResponseReplayState::Completed { response, .. }) => {
            orchestrator_observability::incr("acp_rest_idempotent_replay_total");
            Ok(Answer {
                status: StatusCode::from_u16(response.status).unwrap_or(spec.success),
                body: response.body,
                replayed: true,
            })
        }
        None => {
            let outcome = run.await;
            let settled = match &outcome {
                Ok(body) if body["status"] != "authentication_required" => {
                    let response = ReplayedResponse {
                        status: spec.success.as_u16(),
                        body: body.clone(),
                    };
                    store
                        .complete(&replay_key, fingerprint, response, expires_at)
                        .await
                }
                _ => store.release(&replay_key).await,
            };
            if let Err(error) = settled {
                // The operation ran; only its replay record is missing.
                tracing::error!(error = %error, "idempotency replay record not saved");
            }
            outcome.map(|body| Answer {
                status: spec.success,
                body,
                replayed: false,
            })
        }
    }
}

/// Run one ACP REST operation: `API-Version`, `Idempotency-Key` and
/// authentication first, then `run`, once per key (see [`run_once`]). Errors
/// are ACP `Error` bodies; the key is echoed on success; calls are counted
/// and timed as `acp_rest_<operation>`.
async fn rest<F, Fut>(
    replay: Arc<dyn ResponseReplayStore>,
    spec: Rest,
    headers: &HeaderMap,
    auth: Result<AuthContextExtractor, ApiError>,
    run: F,
) -> Response
where
    F: FnOnce(AuthContext, Option<String>) -> Fut,
    Fut: Future<Output = Result<Value, AcpError>>,
{
    let started = Instant::now();
    let key = headers
        .get(&IDEMPOTENCY_KEY)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let outcome = async {
        negotiate_acp_version(headers.get("api-version").and_then(|v| v.to_str().ok()))?;
        let keyed = match (&spec.keyed, &key) {
            (Some(_), None) => {
                return Err(AcpError::invalid(
                    "idempotency_key_required",
                    "Idempotency-Key header is required",
                    None,
                ))
            }
            (Some(fingerprint), Some(key)) => Some((fingerprint.clone(), key.clone())),
            (None, _) => None,
        };
        let AuthContextExtractor(auth) = auth.map_err(|e| AcpError::from_api(e, "not_found"))?;
        match keyed {
            Some((fingerprint, key)) => {
                let tenant_id = auth.tenant_id.clone();
                let run = run(auth, Some(key.clone()));
                run_once(replay.as_ref(), &spec, &tenant_id, &key, &fingerprint, run).await
            }
            None => run(auth, key.clone()).await.map(|body| Answer {
                status: spec.success,
                body,
                replayed: false,
            }),
        }
    }
    .await;
    let status = match &outcome {
        Ok(_) => "success".to_string(),
        Err(error) => error.code().to_string(),
    };
    orchestrator_observability::observe_operation(
        &format!("acp_rest_{}", spec.operation),
        &status,
        started.elapsed().as_secs_f64(),
    );
    match outcome {
        Ok(answer) => {
            let mut response = (answer.status, Json(answer.body)).into_response();
            if let Some(value) = key.and_then(|k| HeaderValue::from_str(&k).ok()) {
                response.headers_mut().insert(IDEMPOTENCY_KEY, value);
            }
            if answer.replayed {
                response
                    .headers_mut()
                    .insert(IDEMPOTENT_REPLAYED, HeaderValue::from_static("true"));
            }
            response
        }
        Err(error) => {
            let in_flight = error.code() == "idempotency_in_flight";
            let mut response = error.into_response();
            if in_flight {
                response.headers_mut().insert(
                    RETRY_AFTER,
                    HeaderValue::from(IN_FLIGHT_RETRY_AFTER_SECONDS),
                );
            }
            response
        }
    }
}

/// A JSON request body; `None` when the body is empty.
fn json_body(body: &Bytes) -> Result<Option<Value>, AcpError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(body)
        .map(Some)
        .map_err(|e| AcpError::invalid("invalid_json", format!("body is not JSON: {e}"), None))
}

fn required_body(body: &Bytes) -> Result<Value, AcpError> {
    json_body(body)?
        .ok_or_else(|| AcpError::invalid("invalid_json", "a JSON body is required", None))
}

/// POST /api/v1/acp/checkout_sessions
pub(crate) async fn create_checkout_session(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "create_checkout_session",
        keyed: Some(fingerprint("", &body)),
        success: StatusCode::CREATED,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move {
            run_acp_create_session(&state, &auth, None, &required_body(&body)?).await
        },
    )
    .await
}

/// GET /api/v1/acp/checkout_sessions/{id}
pub(crate) async fn get_checkout_session(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let spec = Rest {
        operation: "get_checkout_session",
        keyed: None,
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move { run_acp_get_session(&state, &auth, &id).await },
    )
    .await
}

/// POST /api/v1/acp/checkout_sessions/{id} (and the earlier PUT)
pub(crate) async fn update_checkout_session(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "update_checkout_session",
        keyed: Some(fingerprint(&id, &body)),
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move {
            run_acp_update_session(&state, &auth, &id, &required_body(&body)?).await
        },
    )
    .await
}

/// POST /api/v1/acp/checkout_sessions/{id}/complete
pub(crate) async fn complete_checkout_session(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "complete_checkout_session",
        keyed: Some(fingerprint(&id, &body)),
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, key| async move {
            let key = key.unwrap_or_default();
            run_acp_complete_session(&state, &auth, &id, key, &required_body(&body)?).await
        },
    )
    .await
}

/// POST /api/v1/acp/checkout_sessions/{id}/cancel
pub(crate) async fn cancel_checkout_session(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "cancel_checkout_session",
        keyed: Some(fingerprint(&id, &body)),
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move {
            run_acp_cancel_session(&state, &auth, &id, json_body(&body)?.as_ref()).await
        },
    )
    .await
}

/// POST /api/v1/acp/carts
pub(crate) async fn create_cart(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "create_cart",
        keyed: Some(fingerprint("", &body)),
        success: StatusCode::CREATED,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move { run_acp_create_cart(&state, &auth, &required_body(&body)?).await },
    )
    .await
}

/// GET /api/v1/acp/carts/{id}
pub(crate) async fn get_cart(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let spec = Rest {
        operation: "get_cart",
        keyed: None,
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move { run_acp_get_cart(&state, &auth, &id).await },
    )
    .await
}

/// PUT /api/v1/acp/carts/{id} (full replacement)
pub(crate) async fn update_cart(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let spec = Rest {
        operation: "update_cart",
        keyed: Some(fingerprint(&id, &body)),
        success: StatusCode::OK,
    };
    rest(state.facade.response_replay(), spec, &headers, auth, |auth, _| async move {
        run_acp_update_cart(&state, &auth, &id, &required_body(&body)?).await
    })
    .await
}

/// POST /api/v1/acp/carts/{id}/cancel
pub(crate) async fn cancel_cart(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let spec = Rest {
        operation: "cancel_cart",
        keyed: Some(fingerprint(&id, &Bytes::new())),
        success: StatusCode::OK,
    };
    rest(
        state.facade.response_replay(),
        spec,
        &headers,
        auth,
        |auth, _| async move { run_acp_cancel_cart(&state, &auth, &id).await },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use orchestrator_runtime::InMemoryResponseReplayStore;

    fn headers(key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("api-version", HeaderValue::from_static(ACP_API_VERSION));
        headers.insert(IDEMPOTENCY_KEY, HeaderValue::from_str(key).unwrap());
        headers
    }

    fn caller() -> Result<AuthContextExtractor, ApiError> {
        Ok(AuthContextExtractor(AuthContext {
            caller_id: "caller".to_string(),
            tenant_id: "tenant".to_string(),
            scopes: Vec::new(),
        }))
    }

    fn spec(fingerprint: &str) -> Rest {
        Rest {
            operation: "create_checkout_session",
            keyed: Some(fingerprint.to_string()),
            success: StatusCode::CREATED,
        }
    }

    /// A retry that arrives while the first request still runs.
    #[tokio::test]
    async fn a_key_still_in_flight_is_409_with_retry_after() {
        let store = Arc::new(InMemoryResponseReplayStore::default());
        let later = jiff::Timestamp::now().as_second() + 60;
        let replay_key = "acp-rest\u{1f}tenant\u{1f}create_checkout_session\u{1f}k";
        assert!(store
            .claim(replay_key, "first", later)
            .await
            .unwrap()
            .is_none());

        let ran = std::sync::atomic::AtomicBool::new(false);
        let response = rest(
            store.clone(),
            spec("first"),
            &headers("k"),
            caller(),
            |_, _| async {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(json!({}))
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[RETRY_AFTER], "1");
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "not run twice"
        );

        let other = rest(
            store,
            spec("second"),
            &headers("k"),
            caller(),
            |_, _| async { Ok(json!({})) },
        )
        .await;
        assert_eq!(
            other.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "another request under a key in flight is a conflict, not a wait"
        );
    }
}
