//! A completed or canceled checkout is final on every binding: it reads back
//! with its terminal status (and order), and updates, adds, a second complete
//! and cancel-after-complete are refused with each protocol's error.

mod common;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestRequest, TestServer};
use common::ucp_schema::assert_valid;
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::Arc;

const PROFILE: &str = "https://platform.example/profiles/shopping-agent.json";
const UCP_EXTENSION: &str = "https://ucp.dev/2026-08-25/specification/reference";
const ACP_VERSION: &str = "2026-04-17";

fn server() -> TestServer {
    let catalog = MockCatalogProvider::default();
    for id in ["SKU-1", "SKU-2"] {
        catalog.add_item(CatalogItem {
            id: id.to_string(),
            title: format!("Product {id}"),
            price_minor: 1000,
            categories: Vec::new(),
        });
    }
    let facade = orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        Arc::new(MockPaymentProvider),
        Arc::new(MockReceiptProvider),
        orchestrator_core::policy::PolicyEngine::default(),
    );
    TestServer::new(
        app::app().with_state(
            AppState::new(facade)
                .with_discovery_base_url("https://orchestrator.example.com".to_string())
                .with_default_merchant_id("m1".to_string())
                .with_catalog_currency("USD".to_string()),
        ),
    )
}

fn new_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

// --- UCP ------------------------------------------------------------------------

async fn ucp_tool(server: &TestServer, tool: &str, mut arguments: Value) -> Value {
    if arguments.get("meta").is_none() {
        arguments["meta"] = json!({ "ucp-agent": { "profile": PROFILE } });
    }
    server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .await
        .json()
}

fn ucp_payment() -> Value {
    json!({ "payment": { "instruments": [{
        "id": "pi_1", "handler_id": "card", "type": "card",
        "credential": { "type": "token", "token": "tok_visa" }
    }] } })
}

async fn ucp_checkout(server: &TestServer) -> String {
    let created: Value = server
        .post("/api/v1/ucp/checkout-sessions")
        .json(&json!({ "currency": "USD", "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }] }))
        .await
        .json();
    created["id"].as_str().unwrap().to_string()
}

async fn ucp_complete(server: &TestServer, id: &str) -> Value {
    let body = ucp_tool(
        server,
        "complete_checkout",
        json!({
            "meta": { "ucp-agent": { "profile": PROFILE }, "idempotency-key": new_key() },
            "id": id,
            "checkout": ucp_payment(),
        }),
    )
    .await;
    body["result"]["structuredContent"].clone()
}

/// A UCP MCP error response: a result whose `messages[0]` carries `code`.
fn assert_ucp_business_error(body: &Value, code: &str) {
    let result = &body["result"]["structuredContent"];
    assert_eq!(result["ucp"]["status"], "error", "{body:#}");
    assert_eq!(result["messages"][0]["code"], code, "{body:#}");
    assert_eq!(result["messages"][0]["severity"], "unrecoverable");
}

#[tokio::test]
async fn a_completed_ucp_checkout_reads_back_completed_on_rest_and_mcp() {
    let server = server();
    let id = ucp_checkout(&server).await;
    let completed = ucp_complete(&server, &id).await;
    assert_eq!(completed["status"], "completed");
    let order_id = completed["order"]["id"].clone();

    let rest: Value = server
        .get(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .await
        .json();
    assert_valid("shopping/checkout.json", &rest);
    assert_eq!(rest["status"], "completed");
    assert_eq!(rest["order"]["id"], order_id);
    assert!(rest["order"]["permalink_url"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://")));

    let mcp = ucp_tool(&server, "get_checkout", json!({ "id": id })).await;
    assert_eq!(mcp["result"]["structuredContent"]["status"], "completed");
}

#[tokio::test]
async fn a_completed_ucp_checkout_refuses_updates_cancel_and_a_second_complete() {
    let server = server();
    let id = ucp_checkout(&server).await;
    ucp_complete(&server, &id).await;

    let update = server
        .put(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .json(&json!({ "currency": "USD", "line_items": [{ "item": { "id": "SKU-2" }, "quantity": 5 }] }))
        .await;
    update.assert_status(StatusCode::CONFLICT);
    assert_eq!(update.json::<Value>()["code"], "CHECKOUT_COMPLETED");

    let cancel = server
        .post(&format!("/api/v1/ucp/checkout-sessions/{id}/cancel"))
        .await;
    cancel.assert_status(StatusCode::CONFLICT);

    let mcp_update = ucp_tool(
        &server,
        "update_checkout",
        json!({ "id": id, "checkout": { "currency": "USD", "line_items": [{ "item": { "id": "SKU-2" }, "quantity": 1 }] } }),
    )
    .await;
    assert_ucp_business_error(&mcp_update, "checkout_completed");

    let again = ucp_tool(
        &server,
        "complete_checkout",
        json!({
            "meta": { "ucp-agent": { "profile": PROFILE }, "idempotency-key": new_key() },
            "id": id,
            "checkout": ucp_payment(),
        }),
    )
    .await;
    assert_ucp_business_error(&again, "checkout_completed");

    // Nothing changed.
    let rest: Value = server
        .get(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .await
        .json();
    assert_eq!(rest["line_items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["status"], "completed");
}

#[tokio::test]
async fn a_canceled_ucp_checkout_refuses_updates() {
    let server = server();
    let id = ucp_checkout(&server).await;
    server
        .post(&format!("/api/v1/ucp/checkout-sessions/{id}/cancel"))
        .await
        .assert_status_ok();
    let update = server
        .put(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .json(&json!({ "currency": "USD", "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 2 }] }))
        .await;
    update.assert_status(StatusCode::CONFLICT);
    assert_eq!(update.json::<Value>()["code"], "CART_CANCELED");
    let rest: Value = server
        .get(&format!("/api/v1/ucp/checkout-sessions/{id}"))
        .await
        .json();
    assert_eq!(rest["status"], "canceled");
}

fn a2a(server: &TestServer, context_id: &str, parts: Value) -> TestRequest {
    server
        .post("/api/v1/a2a/jsonrpc")
        .add_header("ucp-agent", format!("profile=\"{PROFILE}\""))
        .add_header("x-a2a-extensions", UCP_EXTENSION)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "message/send",
            "params": { "message": {
                "role": "user", "kind": "message", "messageId": new_key(),
                "contextId": context_id, "parts": parts,
            } }
        }))
}

#[tokio::test]
async fn a2a_add_to_checkout_after_completion_is_refused() {
    let server = server();
    let id = ucp_checkout(&server).await;
    ucp_complete(&server, &id).await;

    let added: Value = a2a(
        &server,
        &id,
        json!([{ "kind": "data", "data": { "action": "add_to_checkout", "product_id": "SKU-2", "quantity": 1 } }]),
    )
    .await
    .json();
    let checkout = &added["result"]["parts"][0]["data"]["a2a.ucp.checkout"];
    assert_eq!(checkout["ucp"]["status"], "error", "{added:#}");
    assert_eq!(checkout["messages"][0]["code"], "checkout_completed");

    let fetched: Value = a2a(
        &server,
        &id,
        json!([{ "kind": "data", "data": { "action": "get_checkout" } }]),
    )
    .await
    .json();
    let checkout = &fetched["result"]["parts"][0]["data"]["a2a.ucp.checkout"];
    assert_eq!(checkout["status"], "completed", "{fetched:#}");
    assert_eq!(checkout["line_items"].as_array().unwrap().len(), 1);
}

// --- ACP ------------------------------------------------------------------------

fn acp(request: TestRequest) -> TestRequest {
    request
        .add_header(
            HeaderName::from_static("api-version"),
            HeaderValue::from_static(ACP_VERSION),
        )
        .add_header(
            HeaderName::from_static("idempotency-key"),
            HeaderValue::from_str(&new_key()).unwrap(),
        )
}

fn acp_payment() -> Value {
    json!({ "payment_data": {
        "handler_id": "card_tokenized",
        "instrument": { "type": "card", "credential": { "type": "spt", "token": "tok_visa" } }
    } })
}

async fn acp_completed_session(server: &TestServer) -> (String, Value) {
    let created: Value = acp(server.post("/api/v1/acp/checkout_sessions"))
        .json(&json!({ "currency": "usd", "line_items": [{ "id": "SKU-1" }], "capabilities": {} }))
        .await
        .json();
    let id = created["id"].as_str().unwrap().to_string();
    let completed: Value =
        acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")))
            .json(&acp_payment())
            .await
            .json();
    assert_eq!(completed["status"], "completed", "{completed:#}");
    (id, completed)
}

#[tokio::test]
async fn a_completed_acp_session_reads_back_completed_with_its_order() {
    let server = server();
    let (id, completed) = acp_completed_session(&server).await;
    let fetched: Value = acp(server.get(&format!("/api/v1/acp/checkout_sessions/{id}")))
        .await
        .json();
    assert_eq!(fetched["status"], "completed");
    assert_eq!(fetched["order"]["id"], completed["order"]["id"]);

    let mcp: Value = server
        .post("/api/v1/acp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "get_checkout_session", "arguments": {
                "meta": { "api_version": ACP_VERSION }, "id": id
            } }
        }))
        .await
        .json();
    assert_eq!(mcp["result"]["status"], "completed", "{mcp:#}");
}

#[tokio::test]
async fn a_completed_acp_session_refuses_updates_and_cancel() {
    let server = server();
    let (id, _) = acp_completed_session(&server).await;

    let update = acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}")))
        .json(&json!({ "line_items": [{ "id": "SKU-2" }] }))
        .await;
    update.assert_status(StatusCode::CONFLICT);
    assert_eq!(update.json::<Value>()["code"], "checkout_session_completed");

    let cancel = acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel"))).await;
    cancel.assert_status(StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(cancel.json::<Value>()["code"], "session_not_cancelable");

    let again = acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}/complete")))
        .json(&acp_payment())
        .await;
    again.assert_status(StatusCode::CONFLICT);
    assert_eq!(again.json::<Value>()["code"], "checkout_session_completed");

    let mcp_update: Value = server
        .post("/api/v1/acp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "update_checkout_session", "arguments": {
                "meta": { "api_version": ACP_VERSION, "idempotency_key": new_key() },
                "id": id,
                "payload": { "line_items": [{ "id": "SKU-2" }] }
            } }
        }))
        .await
        .json();
    assert_eq!(
        mcp_update["error"]["data"]["code"], "checkout_session_completed",
        "{mcp_update:#}"
    );
}

#[tokio::test]
async fn a_canceled_acp_session_refuses_updates() {
    let server = server();
    let created: Value = acp(server.post("/api/v1/acp/checkout_sessions"))
        .json(&json!({ "currency": "usd", "line_items": [{ "id": "SKU-1" }], "capabilities": {} }))
        .await
        .json();
    let id = created["id"].as_str().unwrap();
    acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}/cancel")))
        .await
        .assert_status_ok();
    let update = acp(server.post(&format!("/api/v1/acp/checkout_sessions/{id}")))
        .json(&json!({ "line_items": [{ "id": "SKU-2" }] }))
        .await;
    update.assert_status(StatusCode::CONFLICT);
    assert_eq!(update.json::<Value>()["code"], "checkout_session_canceled");
}
