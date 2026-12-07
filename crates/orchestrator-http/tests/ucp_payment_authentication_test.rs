//! UCP `2026-08-25` Payment Authentication: 3DS2 step-up surfaced as checkout
//! `actions` (`dev.ucp.common.payment.device_data_collection` and
//! `dev.ucp.common.payment.three_ds_challenge`), on the REST and MCP bindings.
//!
//! The platform finishes the action on the provider's surface and then reads
//! the checkout again; that read moves the checkout on once the provider has
//! the authentication result.

mod common;

use axum_test::TestServer;
use common::ucp_schema::assert_valid;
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

const MCP: &str = "/api/v1/ucp/mcp";
const PROFILE: &str = "https://platform.example/profiles/shopping-agent.json";
const EXTENSION: &str = "dev.ucp.common.payment.authentication";
const CHALLENGE: &str = "dev.ucp.common.payment.three_ds_challenge";
const DEVICE_DATA: &str = "dev.ucp.common.payment.device_data_collection";
const EXTENDED_CHECKOUT: &str =
    "common/payment_authentication.json#/$defs/dev.ucp.shopping.checkout";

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
    TestServer::new(app::app().with_state(
        AppState::new(facade).with_discovery_base_url("https://orchestrator.example.com".into()),
    ))
}

fn server() -> TestServer {
    server_with(Arc::new(MockPaymentProvider))
}

async fn tool(server: &TestServer, name: &str, arguments: Value) -> Value {
    let response = server
        .post(MCP)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body.get("error").is_none(), "{name} failed: {body:#}");
    body["result"]["structuredContent"].clone()
}

fn meta() -> Value {
    json!({ "ucp-agent": { "profile": PROFILE } })
}

fn meta_with_key(key: &str) -> Value {
    json!({ "ucp-agent": { "profile": PROFILE }, "idempotency-key": key })
}

fn payment(token: &str) -> Value {
    json!({
        "payment": {
            "instruments": [{
                "id": "pi_card_1",
                "handler_id": "card",
                "type": "card",
                "credential": { "type": "token", "token": token }
            }]
        }
    })
}

async fn mcp_checkout(server: &TestServer) -> String {
    let created = tool(
        server,
        "create_checkout",
        json!({
            "meta": meta(),
            "checkout": {
                "merchant_id": "m1",
                "currency": "USD",
                "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }],
            }
        }),
    )
    .await;
    created["id"].as_str().unwrap().to_string()
}

async fn mcp_complete(server: &TestServer, id: &str, token: &str, key: &str) -> Value {
    tool(
        server,
        "complete_checkout",
        json!({ "meta": meta_with_key(key), "id": id, "checkout": payment(token) }),
    )
    .await
}

fn new_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[tokio::test]
async fn the_profile_advertises_payment_authentication_when_the_provider_supports_it() {
    let profile: Value = server().get("/.well-known/ucp").await.json();
    let bindings = profile["ucp"]["capabilities"][EXTENSION]
        .as_array()
        .expect("payment authentication is advertised");
    assert_eq!(
        bindings[0]["schema"],
        "https://ucp.dev/2026-08-25/schemas/common/payment_authentication.json"
    );
    assert_eq!(bindings[0]["extends"], json!(["dev.ucp.shopping.checkout"]));
}

#[tokio::test]
async fn the_profile_does_not_advertise_it_without_provider_support() {
    let profile: Value = server_with(Arc::new(NoStepUp))
        .get("/.well-known/ucp")
        .await
        .json();
    assert!(profile["ucp"]["capabilities"].get(EXTENSION).is_none());
}

#[tokio::test]
async fn mcp_complete_returns_a_three_ds_challenge_action() {
    let server = server();
    let id = mcp_checkout(&server).await;
    let checkout = mcp_complete(&server, &id, "tok_3ds_pending", &new_key()).await;

    assert_valid("shopping/checkout.json", &checkout);
    assert_valid(EXTENDED_CHECKOUT, &checkout);
    assert_eq!(checkout["status"], "complete_in_progress");
    assert!(checkout.get("order").is_none());
    let action = &checkout["actions"][CHALLENGE][0];
    assert!(action["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(action["config"]["payment_instrument_id"], "pi_card_1");
    assert!(action["config"]["url"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://")));
    assert_eq!(checkout["payment"]["instruments"][0]["id"], "pi_card_1");
    assert!(checkout["actions"].get(DEVICE_DATA).is_none());
}

#[tokio::test]
async fn device_data_collection_is_its_own_action() {
    let server = server();
    let id = mcp_checkout(&server).await;
    let checkout = mcp_complete(&server, &id, "tok_3ds_device_data", &new_key()).await;
    assert_valid(EXTENDED_CHECKOUT, &checkout);
    assert!(checkout["actions"][DEVICE_DATA][0]["config"]["url"].is_string());
    assert!(checkout["actions"].get(CHALLENGE).is_none());
}

#[tokio::test]
async fn a_retry_with_the_same_key_returns_the_same_pending_action() {
    let server = server();
    let id = mcp_checkout(&server).await;
    let key = new_key();
    let first = mcp_complete(&server, &id, "tok_3ds_pending", &key).await;
    let second = mcp_complete(&server, &id, "tok_3ds_pending", &key).await;
    assert_eq!(second["status"], "complete_in_progress");
    assert_eq!(
        first["actions"][CHALLENGE][0]["id"],
        second["actions"][CHALLENGE][0]["id"]
    );
}

#[tokio::test]
async fn get_checkout_keeps_the_action_while_the_buyer_is_authenticating() {
    let server = server();
    let id = mcp_checkout(&server).await;
    mcp_complete(&server, &id, "tok_3ds_pending", &new_key()).await;
    let fetched = tool(&server, "get_checkout", json!({ "meta": meta(), "id": id })).await;
    assert_valid(EXTENDED_CHECKOUT, &fetched);
    assert_eq!(fetched["status"], "complete_in_progress");
    assert!(fetched["actions"][CHALLENGE].is_array());
}

#[tokio::test]
async fn get_checkout_completes_once_the_provider_has_the_result() {
    let server = server();
    let id = mcp_checkout(&server).await;
    mcp_complete(&server, &id, "tok_3ds_challenge", &new_key()).await;
    let fetched = tool(&server, "get_checkout", json!({ "meta": meta(), "id": id })).await;
    assert_valid("shopping/checkout.json", &fetched);
    assert_eq!(fetched["status"], "completed");
    assert!(
        fetched.get("actions").is_none(),
        "no action remains outstanding"
    );
    let order_id = fetched["order"]["id"].as_str().expect("order placed");
    let order = tool(
        &server,
        "get_order",
        json!({ "meta": meta(), "id": order_id }),
    )
    .await;
    assert_eq!(order["checkout_id"], id);
}

#[tokio::test]
async fn a_denied_authentication_is_reported_as_a_payment_failure() {
    let server = server();
    let id = mcp_checkout(&server).await;
    mcp_complete(&server, &id, "tok_3ds_denied", &new_key()).await;
    let fetched = tool(&server, "get_checkout", json!({ "meta": meta(), "id": id })).await;
    assert_valid("shopping/checkout.json", &fetched);
    assert_ne!(fetched["status"], "completed");
    assert!(fetched.get("order").is_none());
    assert!(fetched.get("actions").is_none());
    assert_eq!(fetched["messages"][0]["code"], "payment_failed");
}

#[tokio::test]
async fn rest_complete_reports_the_step_up_and_rest_get_carries_the_action() {
    let server = server();
    let created: Value = server
        .post("/api/v1/ucp/checkout-sessions")
        .json(&json!({
            "merchant_id": "m1",
            "currency": "USD",
            "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }],
        }))
        .await
        .json();
    let id = created["id"].as_str().unwrap();
    let completed = server
        .post(&format!("/api/v1/ucp/checkout-sessions/{id}/complete"))
        .json(&json!({
            "tenant_id": "dev",
            "merchant_id": "m1",
            "cart_id": id,
            "cart_version": created["version"],
            "currency": "USD",
            "customer": null,
            "location": null,
            "payment_intent": {
                "amount_minor": created["total_minor"],
                "token_or_reference": "tok_3ds_pending",
                "ap2_consent_proof": null,
                "payment_handler_id": "card",
            },
            "idempotency_key": new_key(),
            "payment_instrument_id": "pi_rest_1",
        }))
        .await;
    completed.assert_status_ok();
    let completed: Value = completed.json();
    assert_eq!(completed["status"], "authentication_required");
    assert_eq!(completed["payment_state"], "authentication_pending");
    assert!(completed["authentication"]["challenge_url"].is_string());

    let fetched: Value = server
        .get(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .await
        .json();
    assert_valid(EXTENDED_CHECKOUT, &fetched);
    assert_eq!(fetched["status"], "complete_in_progress");
    assert_eq!(
        fetched["actions"][CHALLENGE][0]["config"]["payment_instrument_id"],
        "pi_rest_1"
    );
}
