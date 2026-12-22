//! UCP cart-to-checkout conversion: `cart_id` on Create Checkout
//! (`specification/shopping/cart`, "Cart-to-Checkout Conversion").
//!
//! The checkout uses the cart's contents, overlapping fields in the request are
//! ignored, and converting a cart twice returns the one checkout it has. The
//! rules are the same over REST, MCP and A2A.

mod common;

use axum_test::{TestResponse, TestServer};
use common::ucp_schema::assert_valid;
use orchestrator_api::{AuthContext, AuthnResolver};
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::Arc;

const PROFILE: &str = "https://platform.example/profile.json";

fn state() -> AppState {
    let catalog = MockCatalogProvider::default();
    for (id, price_minor) in [("SKU-1", 1000), ("SKU-2", 700)] {
        catalog.add_item(CatalogItem {
            id: id.to_string(),
            title: format!("Product {id}"),
            price_minor,
            categories: Vec::new(),
        });
    }
    AppState::new(orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        Arc::new(MockPaymentProvider),
        Arc::new(MockReceiptProvider),
        orchestrator_core::policy::PolicyEngine::default(),
    ))
}

fn server() -> TestServer {
    TestServer::new(app::app().with_state(state()))
}

async fn create_cart(server: &TestServer) -> Value {
    let response = server
        .post("/api/v1/ucp/carts")
        .json(&json!({
            "merchant_id": "m1",
            "currency": "USD",
            "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 2 }],
        }))
        .await;
    response.assert_status_ok();
    response.json()
}

async fn create_checkout(server: &TestServer, body: Value) -> TestResponse {
    server
        .post("/api/v1/ucp/checkout-sessions")
        .json(&body)
        .await
}

async fn mcp_create_checkout(server: &TestServer, checkout: Value) -> Value {
    server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "create_checkout", "arguments": {
                "meta": { "ucp-agent": { "profile": PROFILE } },
                "checkout": checkout,
            }},
        }))
        .await
        .json()
}

/// The checkout holds the cart's two SKU-1 units and nothing else.
fn assert_holds_the_cart(checkout: &Value, cart: &Value) {
    assert_eq!(checkout["id"], cart["id"], "{checkout}");
    assert_eq!(checkout["currency"], "USD");
    assert_eq!(checkout["status"], "ready_for_complete");
    let lines = checkout["line_items"].as_array().expect("line_items");
    assert_eq!(lines.len(), 1, "{checkout}");
    assert_eq!(lines[0]["item"]["id"], "SKU-1");
    assert_eq!(lines[0]["quantity"], 2);
}

#[tokio::test]
async fn a_cart_id_alone_converts_the_cart() {
    let server = server();
    let cart = create_cart(&server).await;
    let response = create_checkout(&server, json!({ "cart_id": cart["id"] })).await;
    response.assert_status_ok();
    let checkout: Value = response.json();
    assert_holds_the_cart(&checkout, &cart);
    assert_valid("shopping/checkout.json", &checkout);
}

/// The specification's own example sends an empty `line_items` beside `cart_id`.
#[tokio::test]
async fn overlapping_fields_are_ignored_for_the_carts() {
    let server = server();
    for overlapping in [
        json!([]),
        json!([{ "item": { "id": "SKU-2" }, "quantity": 9 }]),
    ] {
        let cart = create_cart(&server).await;
        let response = create_checkout(
            &server,
            json!({
                "cart_id": cart["id"], "merchant_id": "other", "currency": "EUR",
                "line_items": overlapping,
            }),
        )
        .await;
        response.assert_status_ok();
        assert_holds_the_cart(&response.json(), &cart);
    }
}

#[tokio::test]
async fn converting_twice_returns_the_existing_checkout() {
    let server = server();
    let cart = create_cart(&server).await;
    let body = json!({ "cart_id": cart["id"] });
    let first: Value = create_checkout(&server, body.clone()).await.json();
    let second = create_checkout(&server, body).await;
    second.assert_status_ok();
    let second: Value = second.json();
    assert_holds_the_cart(&second, &cart);
    assert_eq!(first, second);
}

#[tokio::test]
async fn an_unknown_cart_is_not_found() {
    let server = server();
    for id in [uuid::Uuid::new_v4().to_string(), "cart_abc123".to_string()] {
        create_checkout(&server, json!({ "cart_id": id }))
            .await
            .assert_status_not_found();
    }
}

#[tokio::test]
async fn a_cart_id_that_is_not_a_string_is_refused() {
    let response = create_checkout(
        &server(),
        json!({ "cart_id": 7, "merchant_id": "m1", "currency": "USD", "line_items": [] }),
    )
    .await;
    assert_eq!(response.status_code().as_u16(), 422);
}

#[tokio::test]
async fn a_canceled_cart_cannot_be_converted() {
    let server = server();
    let cart = create_cart(&server).await;
    let id = cart["id"].as_str().unwrap();
    server
        .post(&format!("/api/v1/ucp/carts/{id}/cancel"))
        .await
        .assert_status_ok();
    let response = create_checkout(&server, json!({ "cart_id": id })).await;
    assert_eq!(response.status_code().as_u16(), 409);
    assert_eq!(response.json::<Value>()["code"], "CART_CANCELED");
}

#[tokio::test]
async fn without_a_cart_id_the_currency_is_still_required() {
    let server = server();
    for body in [
        json!({ "merchant_id": "m1", "line_items": [] }),
        json!({ "cart_id": null, "merchant_id": "m1", "line_items": [] }),
    ] {
        let response = create_checkout(&server, body).await;
        assert_eq!(response.status_code().as_u16(), 422);
        assert!(response.text().contains("currency"), "{}", response.text());
    }
}

#[tokio::test]
async fn the_mcp_tool_converts_a_cart() {
    let server = server();
    let cart = create_cart(&server).await;
    let reply = mcp_create_checkout(&server, json!({ "cart_id": cart["id"] })).await;
    assert_holds_the_cart(&reply["result"]["structuredContent"], &cart);

    let unknown = mcp_create_checkout(&server, json!({ "cart_id": "cart_abc123" })).await;
    let error = &unknown["result"]["structuredContent"];
    assert_eq!(error["ucp"]["status"], "error", "{unknown}");
    assert_eq!(error["messages"][0]["code"], "not_found");
}

#[tokio::test]
async fn the_a2a_action_converts_a_cart() {
    let server = server();
    let cart = create_cart(&server).await;
    let response: Value = server
        .post("/api/v1/a2a/jsonrpc")
        .add_header("ucp-agent", format!("profile=\"{PROFILE}\""))
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "message/send",
            "params": { "message": {
                "role": "user", "kind": "message",
                "messageId": uuid::Uuid::new_v4().to_string(),
                "parts": [{ "kind": "data", "data": {
                    "action": "create_checkout",
                    "a2a.ucp.checkout": { "cart_id": cart["id"] },
                }}],
            }},
        }))
        .await
        .json();
    let result = &response["result"];
    assert_eq!(result["contextId"], cart["id"], "{response}");
    assert_holds_the_cart(&result["parts"][0]["data"]["a2a.ucp.checkout"], &cart);
}

/// Two bearer tokens, one per tenant.
struct TwoTenants;

impl AuthnResolver for TwoTenants {
    fn resolve_bearer(&self, token: &str) -> Option<AuthContext> {
        let tenant = token.strip_prefix("token-")?;
        Some(AuthContext {
            caller_id: format!("caller-{tenant}"),
            tenant_id: tenant.to_string(),
            scopes: vec!["checkout:execute".to_string()],
        })
    }
}

#[tokio::test]
async fn another_tenants_cart_is_refused() {
    let server = TestServer::new(
        app::app().with_state(
            state()
                .production_mode(true)
                .with_authn(Arc::new(TwoTenants)),
        ),
    );
    let cart: Value = server
        .post("/api/v1/ucp/carts")
        .add_header("authorization", "Bearer token-a")
        .json(&json!({ "merchant_id": "m1", "currency": "USD", "line_items": [] }))
        .await
        .json();
    let response = server
        .post("/api/v1/ucp/checkout-sessions")
        .add_header("authorization", "Bearer token-b")
        .json(&json!({ "cart_id": cart["id"] }))
        .await;
    response.assert_status_forbidden();
    assert_eq!(response.json::<Value>()["code"], "TENANT_MISMATCH");
}

#[tokio::test]
async fn conversions_are_counted() {
    let server = server();
    let cart = create_cart(&server).await;
    for _ in 0..2 {
        create_checkout(&server, json!({ "cart_id": cart["id"] }))
            .await
            .assert_status_ok();
    }
    let metrics = server.get("/metrics").await.text();
    for name in [
        "ucp_checkout_from_cart_total",
        "ucp_checkout_from_cart_existing_total",
    ] {
        assert!(metrics.contains(name), "{name} missing from /metrics");
    }
}
