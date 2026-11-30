//! ACP `2026-04-17` delegate authentication (3DS2), seller side: completing a
//! session that needs 3DS2 answers `authentication_required` with
//! `authentication_metadata`; the agent authenticates with its authentication
//! provider and completes again with `authentication_result`.

use axum::http::{HeaderName, HeaderValue};
use axum_test::{TestRequest, TestServer};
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
        title: "Test Product".to_string(),
        price_minor: 1000,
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
    TestServer::new(app::app().with_state(AppState::new(facade)))
}

fn server() -> TestServer {
    server_with(Arc::new(MockPaymentProvider))
}

fn acp(request: TestRequest, key: &str) -> TestRequest {
    request
        .add_header(
            HeaderName::from_static("api-version"),
            HeaderValue::from_static("2026-04-17"),
        )
        .add_header(
            HeaderName::from_static("idempotency-key"),
            HeaderValue::from_str(key).unwrap(),
        )
}

async fn session(server: &TestServer) -> String {
    let created: Value = acp(server.post("/api/v1/acp/checkout_sessions"), "create")
        .json(&json!({
            "merchant_id": "m1",
            "currency": "USD",
            "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }]
        }))
        .await
        .json();
    created["id"].as_str().unwrap().to_string()
}

fn complete_body(token: &str, key: &str, authentication_result: Option<Value>) -> Value {
    let mut body = json!({
        "tenant_id": "dev",
        "merchant_id": "m1",
        "idempotency_key": key,
        // SKU-1 is 1000; the mock tax provider adds 10%.
        "payment_data": { "token": token, "amount_minor": 1100 }
    });
    if let Some(result) = authentication_result {
        body["authentication_result"] = result;
    }
    body
}

async fn complete(server: &TestServer, id: &str, body: Value) -> axum_test::TestResponse {
    acp(
        server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")),
        body["idempotency_key"].as_str().unwrap(),
    )
    .json(&body)
    .await
}

async fn get_session(server: &TestServer, id: &str) -> Value {
    acp(
        server.get(&format!("/api/v1/acp/checkout_sessions/{id}")),
        "get",
    )
    .await
    .json()
}

fn authenticated() -> Value {
    json!({
        "outcome": "authenticated",
        "outcome_details": {
            "three_ds_cryptogram": "AAABBBCCC",
            "electronic_commerce_indicator": "05",
            "transaction_id": "ds_txn_1",
            "version": "2.2.0"
        }
    })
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
async fn completing_a_3ds_session_asks_for_authentication() {
    let server = server();
    let id = session(&server).await;
    let response = complete(&server, &id, complete_body("tok_3ds_pending", "k1", None)).await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["status"], "authentication_required");
    let authentication = &body["authentication"];
    assert_eq!(authentication["directory_server"], "visa");
    assert!(authentication["acquirer_details"]["acquirer_bin"].is_string());

    let session = get_session(&server, &id).await;
    assert_eq!(session["status"], "authentication_required");
    let metadata = &session["authentication_metadata"];
    assert_eq!(metadata["directory_server"], "visa");
    for field in [
        "acquirer_bin",
        "acquirer_country",
        "acquirer_merchant_id",
        "merchant_name",
    ] {
        assert!(
            metadata["acquirer_details"][field].is_string(),
            "{field} missing"
        );
    }
    assert_eq!(session["messages"][0]["type"], "error");
    assert_eq!(session["messages"][0]["code"], "requires_3ds");
}

#[tokio::test]
async fn retrying_the_first_complete_returns_the_pending_authentication() {
    let server = server();
    let id = session(&server).await;
    let first: Value = complete(&server, &id, complete_body("tok_3ds_pending", "k2", None))
        .await
        .json();
    let retry = complete(&server, &id, complete_body("tok_3ds_pending", "k2", None)).await;
    retry.assert_status_ok();
    let retry: Value = retry.json();
    assert_eq!(retry["status"], "authentication_required");
    assert_eq!(retry["transaction_id"], first["transaction_id"]);
}

#[tokio::test]
async fn completing_with_an_authentication_result_places_the_order() {
    let server = server();
    let id = session(&server).await;
    complete(&server, &id, complete_body("tok_3ds_pending", "k3", None)).await;
    let response = complete(
        &server,
        &id,
        complete_body("tok_3ds_pending", "k3-auth", Some(authenticated())),
    )
    .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["status"], "completed");
    assert!(body["order_id"].is_string());
    assert_eq!(get_session(&server, &id).await["status"], "completed");
}

#[tokio::test]
async fn a_failed_authentication_result_declines_the_payment() {
    let server = server();
    let id = session(&server).await;
    complete(&server, &id, complete_body("tok_3ds_pending", "k4", None)).await;
    let body: Value = complete(
        &server,
        &id,
        complete_body(
            "tok_3ds_pending",
            "k4-auth",
            Some(json!({ "outcome": "denied" })),
        ),
    )
    .await
    .json();
    assert_eq!(body["status"], "auth_failed");
    let session = get_session(&server, &id).await;
    assert_ne!(session["status"], "completed");
    assert_eq!(session["messages"][0]["code"], "payment_declined");
}

#[tokio::test]
async fn an_authenticated_result_without_outcome_details_is_invalid() {
    let server = server();
    let id = session(&server).await;
    complete(&server, &id, complete_body("tok_3ds_pending", "k5", None)).await;
    let response = complete(
        &server,
        &id,
        complete_body(
            "tok_3ds_pending",
            "k5-auth",
            Some(json!({ "outcome": "authenticated" })),
        ),
    )
    .await;
    assert_eq!(response.status_code().as_u16(), 400);
}

#[tokio::test]
async fn an_authentication_result_with_nothing_pending_is_a_conflict() {
    let server = server();
    let id = session(&server).await;
    let response = complete(
        &server,
        &id,
        complete_body("tok_visa", "k6", Some(authenticated())),
    )
    .await;
    assert_eq!(response.status_code().as_u16(), 409);
}
