//! ACP `2026-04-17` delegate authentication (3DS2), seller side, on the REST
//! binding and the ACP MCP binding: completing a session whose payment needs
//! 3DS2 answers `authentication_required` with `authentication_metadata`; the
//! agent authenticates with its authentication provider and completes again
//! with `authentication_result`.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestRequest, TestResponse, TestServer};
use orchestrator_core::contract::{CheckoutRequest, PaymentLifecycleRequest};
use orchestrator_http::{app, AppState};
use provider_contracts::{
    AuthResult, CatalogItem, PaymentError, PaymentOperationResult, PaymentProvider,
};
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

fn assert_acp_valid(name: &str, instance: &Value) {
    let defs: Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{SCHEMAS}/schema.agentic_checkout.json")).unwrap(),
    )
    .unwrap();
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": format!("#/$defs/{name}"),
        "$defs": defs["$defs"],
    });
    let validator = jsonschema::validator_for(&schema).expect("ACP schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "instance violates ACP {name}:\n{}\n{instance:#}",
        errors.join("\n")
    );
}

/// A payment provider without 3DS2 support.
struct NoStepUp;

#[async_trait::async_trait]
impl PaymentProvider for NoStepUp {
    async fn authorize(&self, request: &CheckoutRequest) -> Result<AuthResult, PaymentError> {
        MockPaymentProvider.authorize(request).await
    }
    async fn capture(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        MockPaymentProvider.capture(request).await
    }
    async fn void(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        MockPaymentProvider.void(request).await
    }
    async fn refund(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        MockPaymentProvider.refund(request).await
    }
}

fn server_with(payment: Arc<dyn PaymentProvider>) -> TestServer {
    let catalog = MockCatalogProvider::default();
    catalog.add_item(CatalogItem {
        id: "SKU-1".to_string(),
        title: "Product".to_string(),
        price_minor: 1000,
        categories: Vec::new(),
    });
    let facade = orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        payment,
        Arc::new(MockReceiptProvider),
        orchestrator_core::policy::PolicyEngine::default(),
    );
    TestServer::new(
        app::app().with_state(
            AppState::new(facade)
                .with_discovery_base_url("https://orchestrator.example.com".to_string())
                .with_default_merchant_id("m-1".to_string()),
        ),
    )
}

fn server() -> TestServer {
    server_with(Arc::new(MockPaymentProvider))
}

fn acp(request: TestRequest, key: &str) -> TestRequest {
    request
        .add_header(
            HeaderName::from_static("api-version"),
            HeaderValue::from_static(API_VERSION),
        )
        .add_header(
            HeaderName::from_static("idempotency-key"),
            HeaderValue::from_str(key).unwrap(),
        )
}

fn new_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn pay(token: &str) -> Value {
    json!({
        "payment_data": {
            "handler_id": "card_tokenized",
            "instrument": { "type": "card", "credential": { "type": "spt", "token": token } }
        }
    })
}

fn pay_with_result(token: &str, result: Value) -> Value {
    let mut body = pay(token);
    body["authentication_result"] = result;
    body
}

fn authenticated() -> Value {
    json!({
        "outcome": "authenticated",
        "outcome_details": {
            "three_ds_cryptogram": "AAABBBCCCDDDEEEFFFGGGHHHIII=",
            "electronic_commerce_indicator": "05",
            "transaction_id": "ds_txn_1",
            "version": "2.2.0"
        }
    })
}

async fn rest_session(server: &TestServer) -> String {
    let created: Value = acp(server.post("/api/v1/acp/checkout_sessions"), &new_key())
        .json(&json!({ "currency": "usd", "line_items": [{ "id": "SKU-1" }], "capabilities": {} }))
        .await
        .json();
    created["id"].as_str().unwrap().to_string()
}

async fn rest_complete(server: &TestServer, id: &str, key: &str, body: Value) -> TestResponse {
    acp(
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
        key,
    )
    .json(&body)
    .await
}

async fn rest_get(server: &TestServer, id: &str) -> Value {
    acp(
        server.get(&format!("/api/v1/acp/checkout_sessions/{id}")),
        &new_key(),
    )
    .await
    .json()
}

fn assert_authentication_required(session: &Value) {
    assert_acp_valid("CheckoutSession", session);
    assert_eq!(session["status"], "authentication_required", "{session:#}");
    let metadata = &session["authentication_metadata"];
    assert_eq!(metadata["directory_server"], "visa");
    assert!(metadata["acquirer_details"]["acquirer_bin"].is_string());
    let message = &session["messages"][0];
    assert_eq!(message["type"], "error");
    assert_eq!(message["code"], "requires_3ds");
}

#[tokio::test]
async fn acp_discovery_advertises_3ds_interventions_only_with_provider_support() {
    let with: Value = server().get("/.well-known/acp.json").await.json();
    assert_eq!(with["capabilities"]["intervention_types"], json!(["3ds"]));

    let without: Value = server_with(Arc::new(NoStepUp))
        .get("/.well-known/acp.json")
        .await
        .json();
    assert!(without["capabilities"].get("intervention_types").is_none());
}

#[tokio::test]
async fn rest_complete_asks_for_authentication_and_get_shows_it() {
    let server = server();
    let id = rest_session(&server).await;
    let response = rest_complete(&server, &id, &new_key(), pay("tok_3ds_pending")).await;
    response.assert_status_ok();
    assert_authentication_required(&response.json());
    assert_authentication_required(&rest_get(&server, &id).await);
}

#[tokio::test]
async fn rest_retry_of_the_first_complete_returns_the_pending_authentication() {
    let server = server();
    let id = rest_session(&server).await;
    let key = new_key();
    rest_complete(&server, &id, &key, pay("tok_3ds_pending")).await;
    let retry = rest_complete(&server, &id, &key, pay("tok_3ds_pending")).await;
    retry.assert_status_ok();
    assert_authentication_required(&retry.json());
}

#[tokio::test]
async fn rest_complete_with_the_result_places_the_order() {
    let server = server();
    let id = rest_session(&server).await;
    rest_complete(&server, &id, &new_key(), pay("tok_3ds_pending")).await;
    let response = rest_complete(
        &server,
        &id,
        &new_key(),
        pay_with_result("tok_3ds_pending", authenticated()),
    )
    .await;
    response.assert_status_ok();
    let session: Value = response.json();
    assert_acp_valid("CheckoutSessionWithOrder", &session);
    assert_eq!(session["status"], "completed");
    assert!(session["order"]["id"].is_string());
    assert!(session.get("authentication_metadata").is_none());
}

#[tokio::test]
async fn a_failed_result_declines_the_payment() {
    let server = server();
    let id = rest_session(&server).await;
    rest_complete(&server, &id, &new_key(), pay("tok_3ds_pending")).await;
    let response = rest_complete(
        &server,
        &id,
        &new_key(),
        pay_with_result("tok_3ds_pending", json!({ "outcome": "denied" })),
    )
    .await;
    response.assert_status(StatusCode::PAYMENT_REQUIRED);
    let error: Value = response.json();
    assert_acp_valid("Error", &error);
    assert_eq!(error["code"], "payment_declined");
    let session = rest_get(&server, &id).await;
    assert_ne!(session["status"], "authentication_required");
    assert_eq!(session["messages"][0]["code"], "payment_declined");
}

#[tokio::test]
async fn an_authenticated_result_without_outcome_details_is_invalid() {
    let server = server();
    let id = rest_session(&server).await;
    rest_complete(&server, &id, &new_key(), pay("tok_3ds_pending")).await;
    let response = rest_complete(
        &server,
        &id,
        &new_key(),
        pay_with_result("tok_3ds_pending", json!({ "outcome": "authenticated" })),
    )
    .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_acp_valid("Error", &response.json());
}

#[tokio::test]
async fn a_result_with_nothing_pending_is_a_conflict() {
    let server = server();
    let id = rest_session(&server).await;
    let response = rest_complete(
        &server,
        &id,
        &new_key(),
        pay_with_result("tok_visa", authenticated()),
    )
    .await;
    response.assert_status(StatusCode::CONFLICT);
    let error: Value = response.json();
    assert_acp_valid("Error", &error);
    assert_eq!(error["code"], "authentication_not_pending");
}

// --- ACP MCP binding ----------------------------------------------------------

async fn mcp(server: &TestServer, tool: &str, arguments: Value) -> Value {
    let body: Value = server
        .post("/api/v1/acp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .await
        .json();
    assert!(body.get("error").is_none(), "{tool} failed: {body:#}");
    body["result"]["structuredContent"].clone()
}

fn meta_with_key(key: &str) -> Value {
    json!({ "api_version": API_VERSION, "idempotency_key": key })
}

#[tokio::test]
async fn mcp_runs_the_same_delegate_authentication_flow() {
    let server = server();
    let created = mcp(
        &server,
        "create_checkout_session",
        json!({
            "meta": { "api_version": API_VERSION },
            "payload": { "currency": "usd", "line_items": [{ "id": "SKU-1" }], "capabilities": {} }
        }),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();

    let paused = mcp(
        &server,
        "complete_checkout_session",
        json!({ "meta": meta_with_key(&new_key()), "id": id, "payload": pay("tok_3ds_pending") }),
    )
    .await;
    assert_authentication_required(&paused);

    let fetched = mcp(
        &server,
        "get_checkout_session",
        json!({ "meta": { "api_version": API_VERSION }, "id": id }),
    )
    .await;
    assert_authentication_required(&fetched);

    let completed = mcp(
        &server,
        "complete_checkout_session",
        json!({
            "meta": meta_with_key(&new_key()),
            "id": id,
            "payload": pay_with_result("tok_3ds_pending", authenticated()),
        }),
    )
    .await;
    assert_eq!(completed["status"], "completed");
    assert!(completed["order"]["id"].is_string());
}
