//! ACP `2026-04-17` REST binding: `/api/v1/acp/checkout_sessions` and
//! `/api/v1/acp/carts` accept and return the shapes of the vendored
//! `openapi.agentic_checkout.yaml` / `openapi.cart.yaml` schemas, and every
//! error body is an ACP `Error`.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestRequest, TestResponse, TestServer};
use orchestrator_api::{AuthContext, AuthnResolver};
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::Arc;

const API_VERSION: &str = "2026-04-17";
const SCHEMAS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/acp/2026-04-17/json-schema"
);

/// The checkout and cart bundles merged, with the cart bundle's references
/// into the checkout bundle made local.
fn acp_defs() -> Value {
    let read = |name: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(format!("{SCHEMAS}/{name}")).unwrap())
            .unwrap()
    };
    let mut defs = read("schema.agentic_checkout.json")["$defs"].clone();
    let cart = read("schema.cart.json")["$defs"]
        .to_string()
        .replace("schema.agentic_checkout.json#/$defs/", "#/$defs/");
    let cart: Value = serde_json::from_str(&cart).unwrap();
    for (name, def) in cart.as_object().unwrap() {
        defs[name] = def.clone();
    }
    defs
}

fn assert_acp_valid(name: &str, instance: &Value) {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": format!("#/$defs/{name}"),
        "$defs": acp_defs(),
    });
    let validator = jsonschema::validator_for(&schema).expect("ACP schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "instance violates ACP 2026-04-17 {name}:\n{}\n{instance:#}",
        errors.join("\n")
    );
}

fn facade() -> orchestrator_api::OrchestratorFacade {
    let catalog = MockCatalogProvider::default();
    for (id, price) in [("SKU-1", 1000), ("SKU-2", 250)] {
        catalog.add_item(CatalogItem {
            id: id.to_string(),
            title: format!("Product {id}"),
            price_minor: price,
            categories: Vec::new(),
        });
    }
    orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        Arc::new(MockPaymentProvider),
        Arc::new(MockReceiptProvider),
        orchestrator_core::policy::PolicyEngine::default(),
    )
}

fn configured(state: AppState) -> AppState {
    state
        .with_discovery_base_url("https://orchestrator.example.com".to_string())
        .with_default_merchant_id("m-1".to_string())
        .with_catalog_currency("USD".to_string())
}

fn server() -> TestServer {
    TestServer::new(app::app().with_state(configured(AppState::new(facade()))))
}

struct TwoTenants;

impl AuthnResolver for TwoTenants {
    fn resolve_bearer(&self, token: &str) -> Option<AuthContext> {
        let tenant = match token {
            "token-a" => "tenant-a",
            "token-b" => "tenant-b",
            _ => return None,
        };
        Some(AuthContext {
            caller_id: format!("caller-{tenant}"),
            tenant_id: tenant.to_string(),
            scopes: vec!["checkout:execute".to_string()],
        })
    }
}

fn two_tenant_server() -> TestServer {
    TestServer::new(
        app::app().with_state(
            configured(AppState::new(facade()))
                .production_mode(true)
                .with_authn(Arc::new(TwoTenants)),
        ),
    )
}

fn header(request: TestRequest, name: &'static str, value: &str) -> TestRequest {
    request.add_header(
        HeaderName::from_static(name),
        HeaderValue::from_str(value).unwrap(),
    )
}

/// An ACP request with `API-Version` and, when given, `Idempotency-Key`.
fn acp(request: TestRequest, key: Option<&str>) -> TestRequest {
    let request = header(request, "api-version", API_VERSION);
    match key {
        Some(key) => header(request, "idempotency-key", key),
        None => request,
    }
}

fn new_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn create_body(items: &[&str]) -> Value {
    let line_items: Vec<Value> = items.iter().map(|id| json!({ "id": id })).collect();
    json!({ "currency": "usd", "line_items": line_items, "capabilities": {} })
}

fn complete_body() -> Value {
    json!({
        "buyer": { "first_name": "Ada", "last_name": "Lovelace", "email": "ada@example.com" },
        "payment_data": {
            "handler_id": "card_tokenized",
            "instrument": { "type": "card", "credential": { "type": "spt", "token": "tok_visa" } }
        }
    })
}

/// Assert an ACP error response: the status and a valid ACP `Error` body.
fn assert_acp_error(response: &TestResponse, status: StatusCode, code: &str) -> Value {
    response.assert_status(status);
    let body: Value = response.json();
    assert_acp_valid("Error", &body);
    assert_eq!(body["code"], code, "{body:#}");
    body
}

async fn create_session(server: &TestServer, items: &[&str]) -> Value {
    let response = acp(
        server.post("/api/v1/acp/checkout_sessions"),
        Some(&new_key()),
    )
    .json(&create_body(items))
    .await;
    response.assert_status(StatusCode::CREATED);
    response.json()
}

// --- checkout sessions ------------------------------------------------------

#[tokio::test]
async fn create_returns_201_and_a_checkout_session() {
    let server = server();
    let key = new_key();
    let response = acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
        .json(&create_body(&["SKU-1", "SKU-1", "SKU-2"]))
        .await;
    response.assert_status(StatusCode::CREATED);
    assert_eq!(response.header("idempotency-key"), key.as_str());
    let session: Value = response.json();
    assert_acp_valid("CheckoutSession", &session);
    assert!(session["id"].as_str().unwrap().starts_with("cs_"));
    assert_eq!(session["status"], "ready_for_payment");
    assert_eq!(session["protocol"]["version"], API_VERSION);
    let quantities: Vec<(String, u64)> = session["line_items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["item"]["id"].as_str().unwrap().to_string(),
                l["quantity"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        quantities,
        [("SKU-1".to_string(), 2), ("SKU-2".to_string(), 1)]
    );
}

#[tokio::test]
async fn get_and_update_return_checkout_sessions() {
    let server = server();
    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();

    let got = acp(
        server.get(&format!("/api/v1/acp/checkout_sessions/{id}")),
        None,
    )
    .await;
    got.assert_status_ok();
    assert_acp_valid("CheckoutSession", &got.json());

    // ACP updates with POST; the earlier PUT stays as an alias.
    for (request, items) in [
        (
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}")),
            vec!["SKU-2", "SKU-2"],
        ),
        (
            server.put(&format!("/api/v1/acp/checkout_sessions/{id}")),
            vec!["SKU-1"],
        ),
    ] {
        let line_items: Vec<Value> = items.iter().map(|id| json!({ "id": id })).collect();
        let updated = acp(request, Some(&new_key()))
            .json(&json!({ "line_items": line_items }))
            .await;
        updated.assert_status_ok();
        let session: Value = updated.json();
        assert_acp_valid("CheckoutSession", &session);
        assert_eq!(session["line_items"].as_array().unwrap().len(), 1);
        assert_eq!(session["line_items"][0]["item"]["id"], items[0]);
        assert_eq!(session["line_items"][0]["quantity"], items.len());
    }
}

#[tokio::test]
async fn complete_returns_the_session_with_its_order_and_replays_by_key() {
    let server = server();
    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();
    let key = new_key();
    let mut orders = Vec::new();
    for _ in 0..2 {
        let response = acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
            Some(&key),
        )
        .json(&complete_body())
        .await;
        response.assert_status_ok();
        let completed: Value = response.json();
        assert_acp_valid("CheckoutSessionWithOrder", &completed);
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["order"]["checkout_session_id"], id);
        assert!(completed["order"]["permalink_url"]
            .as_str()
            .unwrap()
            .starts_with("https://orchestrator.example.com/"));
        orders.push(completed["order"]["id"].clone());
    }
    assert_eq!(orders[0], orders[1], "same key, same order");

    let other = create_session(&server, &["SKU-1"]).await;
    let conflict = acp(
        server.post(&format!(
            "/api/v1/acp/checkout_sessions/{}/complete",
            other["id"].as_str().unwrap()
        )),
        Some(&key),
    )
    .json(&complete_body())
    .await;
    assert_acp_error(
        &conflict,
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_conflict",
    );
}

#[tokio::test]
async fn cancel_takes_an_optional_body_and_refuses_a_second_cancel() {
    let server = server();
    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();
    let canceled = acp(
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel")),
        Some(&new_key()),
    )
    .json(&json!({ "intent_trace": { "reason_code": "price_sensitivity" } }))
    .await;
    canceled.assert_status_ok();
    let session: Value = canceled.json();
    assert_acp_valid("CheckoutSession", &session);
    assert_eq!(session["status"], "canceled");

    let again = acp(
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel")),
        Some(&new_key()),
    )
    .await;
    assert_acp_error(
        &again,
        StatusCode::METHOD_NOT_ALLOWED,
        "session_not_cancelable",
    );
}

// --- errors -----------------------------------------------------------------

#[tokio::test]
async fn headers_are_required_and_errors_are_acp_errors() {
    let server = server();
    let no_version = server
        .post("/api/v1/acp/checkout_sessions")
        .add_header(
            HeaderName::from_static("idempotency-key"),
            HeaderValue::from_static("k-1"),
        )
        .json(&create_body(&["SKU-1"]))
        .await;
    let body = assert_acp_error(&no_version, StatusCode::BAD_REQUEST, "missing_api_version");
    assert_eq!(body["supported_versions"], json!([API_VERSION]));

    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();
    for request in [
        server.post("/api/v1/acp/checkout_sessions"),
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}")),
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel")),
        server.post("/api/v1/acp/carts"),
    ] {
        let response = acp(request, None).json(&create_body(&["SKU-1"])).await;
        assert_acp_error(
            &response,
            StatusCode::BAD_REQUEST,
            "idempotency_key_required",
        );
    }
}

#[tokio::test]
async fn a_pre_2026_04_17_body_is_an_invalid_request() {
    let legacy = json!({
        "merchant_id": "m1",
        "currency": "USD",
        "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }]
    });
    let response = acp(
        server().post("/api/v1/acp/checkout_sessions"),
        Some(&new_key()),
    )
    .json(&legacy)
    .await;
    let body = assert_acp_error(&response, StatusCode::BAD_REQUEST, "invalid_payload");
    assert_eq!(body["type"], "invalid_request");
    assert!(body["param"].as_str().unwrap().starts_with("$"), "{body:#}");
}

#[tokio::test]
async fn an_unknown_session_is_404_session_not_found() {
    let response = acp(
        server().get("/api/v1/acp/checkout_sessions/cs_00000000-0000-0000-0000-000000000000"),
        None,
    )
    .await;
    assert_acp_error(&response, StatusCode::NOT_FOUND, "session_not_found");
}

#[tokio::test]
async fn without_a_default_merchant_a_session_is_refused() {
    let server = TestServer::new(app::app().with_state(AppState::new(facade())));
    let response = acp(
        server.post("/api/v1/acp/checkout_sessions"),
        Some(&new_key()),
    )
    .json(&create_body(&["SKU-1"]))
    .await;
    assert_acp_error(&response, StatusCode::BAD_REQUEST, "merchant_required");
}

#[tokio::test]
async fn the_tenant_comes_from_authentication() {
    let server = two_tenant_server();
    let created = header(
        acp(
            server.post("/api/v1/acp/checkout_sessions"),
            Some(&new_key()),
        ),
        "authorization",
        "Bearer token-a",
    )
    .json(&create_body(&["SKU-1"]))
    .await;
    created.assert_status(StatusCode::CREATED);
    let id = created.json::<Value>()["id"].as_str().unwrap().to_string();
    let stolen = header(
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
            Some(&new_key()),
        ),
        "authorization",
        "Bearer token-b",
    )
    .json(&complete_body())
    .await;
    assert_acp_error(&stolen, StatusCode::FORBIDDEN, "forbidden");
    let mine = header(
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
            Some(&new_key()),
        ),
        "authorization",
        "Bearer token-a",
    )
    .json(&complete_body())
    .await;
    mine.assert_status_ok();
}

// --- carts ------------------------------------------------------------------

#[tokio::test]
async fn cart_lifecycle_uses_the_acp_cart_shapes() {
    let server = server();
    let created = acp(server.post("/api/v1/acp/carts"), Some(&new_key()))
        .json(&json!({ "line_items": [{ "id": "SKU-1" }], "buyer": { "email": "b@example.com" } }))
        .await;
    created.assert_status(StatusCode::CREATED);
    let cart: Value = created.json();
    assert_acp_valid("Cart", &cart);
    let id = cart["id"].as_str().unwrap();
    assert!(id.starts_with("cart_"));
    assert_eq!(cart["currency"], "USD");

    let got = acp(server.get(&format!("/api/v1/acp/carts/{id}")), None).await;
    got.assert_status_ok();
    assert_acp_valid("Cart", &got.json());

    let updated = acp(
        server.put(&format!("/api/v1/acp/carts/{id}")),
        Some(&new_key()),
    )
    .json(&json!({ "line_items": [{ "id": "SKU-2" }, { "id": "SKU-2" }, { "id": "SKU-2" }] }))
    .await;
    updated.assert_status_ok();
    let cart: Value = updated.json();
    assert_acp_valid("Cart", &cart);
    assert_eq!(cart["line_items"].as_array().unwrap().len(), 1);
    assert_eq!(cart["line_items"][0]["item"]["id"], "SKU-2");
    assert_eq!(cart["line_items"][0]["quantity"], 3);

    let canceled = acp(
        server.post(&format!("/api/v1/acp/carts/{id}/cancel")),
        Some(&new_key()),
    )
    .await;
    canceled.assert_status_ok();
    assert_acp_valid("Cart", &canceled.json());

    // A canceled cart is gone: ACP carts have no status to show it.
    let gone = acp(server.get(&format!("/api/v1/acp/carts/{id}")), None).await;
    assert_acp_error(&gone, StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn a_cart_needs_a_configured_currency() {
    let server = TestServer::new(
        app::app().with_state(AppState::new(facade()).with_default_merchant_id("m-1".to_string())),
    );
    let response = acp(server.post("/api/v1/acp/carts"), Some(&new_key()))
        .json(&json!({ "line_items": [{ "id": "SKU-1" }] }))
        .await;
    assert_acp_error(&response, StatusCode::BAD_REQUEST, "currency_required");
}

// --- metrics ----------------------------------------------------------------

#[tokio::test]
async fn rest_calls_are_counted_timed_and_errors_labelled_by_code() {
    let server = server();
    create_session(&server, &["SKU-1"]).await;
    acp(
        server.get("/api/v1/acp/checkout_sessions/cs_00000000-0000-0000-0000-000000000000"),
        None,
    )
    .await;
    let metrics = server.get("/metrics").await.text();
    for line in [
        r#"orchestrator_operation_calls_total{operation="acp_rest_create_checkout_session",status="success"}"#,
        r#"orchestrator_operation_calls_total{operation="acp_rest_get_checkout_session",status="session_not_found"}"#,
        r#"orchestrator_operation_latency_seconds_count{operation="acp_rest_create_checkout_session",status="success"}"#,
    ] {
        assert!(metrics.contains(line), "missing {line}\n{metrics}");
    }
}

// --- Idempotency-Key replay -------------------------------------------------

fn replayed(response: &TestResponse) -> Option<String> {
    response
        .maybe_header("idempotent-replayed")
        .map(|v| v.to_str().unwrap().to_string())
}

#[tokio::test]
async fn a_retried_create_replays_the_first_session() {
    let server = server();
    let key = new_key();
    let send = || {
        acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key)).json(&create_body(&["SKU-1"]))
    };
    let first = send().await;
    first.assert_status(StatusCode::CREATED);
    assert_eq!(replayed(&first), None);
    let retry = send().await;
    retry.assert_status(StatusCode::CREATED);
    assert_eq!(replayed(&retry).as_deref(), Some("true"));
    assert_eq!(retry.header("idempotency-key"), key.as_str());
    assert_eq!(
        retry.json::<Value>(),
        first.json::<Value>(),
        "same key, same session"
    );
}

#[tokio::test]
async fn a_key_reused_with_a_different_request_is_a_conflict() {
    let server = server();
    let key = new_key();
    acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
        .json(&create_body(&["SKU-1"]))
        .await
        .assert_status(StatusCode::CREATED);
    let other_body = acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
        .json(&create_body(&["SKU-2"]))
        .await;
    assert_acp_error(
        &other_body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_conflict",
    );

    // Same endpoint, another session: the request differs too.
    let a = create_session(&server, &["SKU-1"]).await;
    let b = create_session(&server, &["SKU-1"]).await;
    let update_key = new_key();
    let update = |id: &str| {
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}")),
            Some(&update_key),
        )
        .json(&json!({ "line_items": [{ "id": "SKU-2" }] }))
    };
    update(a["id"].as_str().unwrap()).await.assert_status_ok();
    assert_acp_error(
        &update(b["id"].as_str().unwrap()).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_conflict",
    );
}

#[tokio::test]
async fn keys_are_scoped_to_the_endpoint_and_the_caller() {
    let server = two_tenant_server();
    let key = new_key();
    let as_tenant = |request: TestRequest, token: &str| {
        header(
            acp(request, Some(&key)),
            "authorization",
            &format!("Bearer {token}"),
        )
    };
    let a = as_tenant(server.post("/api/v1/acp/checkout_sessions"), "token-a")
        .json(&create_body(&["SKU-1"]))
        .await;
    a.assert_status(StatusCode::CREATED);
    let b = as_tenant(server.post("/api/v1/acp/checkout_sessions"), "token-b")
        .json(&create_body(&["SKU-1"]))
        .await;
    b.assert_status(StatusCode::CREATED);
    assert_eq!(replayed(&b), None, "another caller's key is not replayed");
    assert_ne!(a.json::<Value>()["id"], b.json::<Value>()["id"]);

    let cart = as_tenant(server.post("/api/v1/acp/carts"), "token-a")
        .json(&json!({ "line_items": [{ "id": "SKU-1" }] }))
        .await;
    cart.assert_status(StatusCode::CREATED);
    assert_eq!(
        replayed(&cart),
        None,
        "another endpoint's key is not replayed"
    );
}

#[tokio::test]
async fn a_failed_request_does_not_spend_its_key() {
    let server = server();
    let key = new_key();
    let refused = acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
        .json(&json!({ "line_items": "not a list" }))
        .await;
    refused.assert_status(StatusCode::BAD_REQUEST);
    let fixed = acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
        .json(&create_body(&["SKU-1"]))
        .await;
    fixed.assert_status(StatusCode::CREATED);
    assert_eq!(replayed(&fixed), None);
}

#[tokio::test]
async fn retried_update_and_cancel_replay_instead_of_running_again() {
    let server = server();
    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();

    let update_key = new_key();
    let update = || {
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}")),
            Some(&update_key),
        )
        .json(&json!({ "line_items": [{ "id": "SKU-2" }] }))
    };
    let first = update().await;
    first.assert_status_ok();
    let retry = update().await;
    retry.assert_status_ok();
    assert_eq!(replayed(&retry).as_deref(), Some("true"));
    assert_eq!(retry.json::<Value>(), first.json::<Value>());

    let cancel_key = new_key();
    let cancel = || {
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel")),
            Some(&cancel_key),
        )
    };
    cancel().await.assert_status_ok();
    let retry = cancel().await;
    retry.assert_status_ok();
    assert_eq!(replayed(&retry).as_deref(), Some("true"));
    assert_eq!(retry.json::<Value>()["status"], "canceled");
}

#[tokio::test]
async fn a_retried_complete_is_marked_replayed() {
    let server = server();
    let created = create_session(&server, &["SKU-1"]).await;
    let id = created["id"].as_str().unwrap();
    let key = new_key();
    let complete = || {
        acp(
            server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
            Some(&key),
        )
        .json(&complete_body())
    };
    let first = complete().await;
    first.assert_status_ok();
    assert_eq!(replayed(&first), None);
    let retry = complete().await;
    retry.assert_status_ok();
    assert_eq!(replayed(&retry).as_deref(), Some("true"));
    assert_eq!(retry.json::<Value>(), first.json::<Value>());
}

#[tokio::test]
async fn retried_cart_operations_replay() {
    let server = server();
    let key = new_key();
    let create = || {
        acp(server.post("/api/v1/acp/carts"), Some(&key))
            .json(&json!({ "line_items": [{ "id": "SKU-1" }] }))
    };
    let first = create().await;
    first.assert_status(StatusCode::CREATED);
    let retry = create().await;
    retry.assert_status(StatusCode::CREATED);
    assert_eq!(replayed(&retry).as_deref(), Some("true"));
    let cart: Value = first.json();
    assert_eq!(retry.json::<Value>()["id"], cart["id"]);
    let id = cart["id"].as_str().unwrap();

    let update_key = new_key();
    for attempt in 0..2 {
        let updated = acp(
            server.put(&format!("/api/v1/acp/carts/{id}")),
            Some(&update_key),
        )
        .json(&json!({ "line_items": [{ "id": "SKU-2" }] }))
        .await;
        updated.assert_status_ok();
        assert_eq!(replayed(&updated).is_some(), attempt == 1);
    }

    let cancel_key = new_key();
    for attempt in 0..2 {
        let canceled = acp(
            server.post(&format!("/api/v1/acp/carts/{id}/cancel")),
            Some(&cancel_key),
        )
        .await;
        canceled.assert_status_ok();
        assert_eq!(replayed(&canceled).is_some(), attempt == 1);
    }
}

#[tokio::test]
async fn replays_and_conflicts_are_counted() {
    let server = server();
    let key = new_key();
    for items in [["SKU-1"], ["SKU-1"], ["SKU-2"]] {
        acp(server.post("/api/v1/acp/checkout_sessions"), Some(&key))
            .json(&create_body(&items))
            .await;
    }
    let metrics = server.get("/metrics").await.text();
    for line in [
        r#"orchestrator_events_total{name="acp_rest_idempotent_replay_total"}"#,
        r#"orchestrator_events_total{name="acp_rest_idempotency_conflict_total"}"#,
        r#"orchestrator_operation_calls_total{operation="acp_rest_create_checkout_session",status="idempotency_conflict"}"#,
    ] {
        assert!(metrics.contains(line), "missing {line}\n{metrics}");
    }
}
