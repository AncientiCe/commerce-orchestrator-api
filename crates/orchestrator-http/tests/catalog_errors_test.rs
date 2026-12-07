//! A catalog item that does not exist is the caller's mistake, answered as
//! "not found" in each binding's own terms; a catalog service that cannot be
//! reached is an outage, answered as unavailable. Neither is a 500.

use async_trait::async_trait;
use axum::http::StatusCode;
use axum_test::TestServer;
use orchestrator_http::{app, AppState};
use provider_contracts::{CatalogError, CatalogItem, CatalogProvider};
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::Arc;

const PROFILE: &str = "https://platform.example/profiles/shopping-agent.json";
const UCP_EXTENSION: &str = "https://ucp.dev/2026-08-25/specification/reference";

/// A catalog service that is down.
struct DownCatalog;

#[async_trait]
impl CatalogProvider for DownCatalog {
    async fn get_item(&self, _item_id: &str) -> Result<CatalogItem, CatalogError> {
        Err(CatalogError::Unavailable("connection refused".to_string()))
    }
}

fn server_with(catalog: Arc<dyn CatalogProvider>) -> TestServer {
    let facade = orchestrator_api::OrchestratorFacade::new(
        catalog,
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

fn server() -> TestServer {
    let catalog = MockCatalogProvider::default();
    catalog.add_item(CatalogItem {
        id: "SKU-1".to_string(),
        title: "Product".to_string(),
        price_minor: 1000,
        categories: Vec::new(),
    });
    server_with(Arc::new(catalog))
}

fn down_server() -> TestServer {
    server_with(Arc::new(DownCatalog))
}

async fn a2a_add(server: &TestServer, product: &str) -> axum_test::TestResponse {
    server
        .post("/api/v1/a2a/jsonrpc")
        .add_header("ucp-agent", format!("profile=\"{PROFILE}\""))
        .add_header("x-a2a-extensions", UCP_EXTENSION)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "message/send",
            "params": { "message": {
                "role": "user",
                "kind": "message",
                "messageId": uuid::Uuid::new_v4().to_string(),
                "parts": [{ "kind": "data", "data": {
                    "action": "add_to_checkout", "product_id": product, "quantity": 1
                } }]
            } }
        }))
        .await
}

async fn acp_create(server: &TestServer, item: &str) -> axum_test::TestResponse {
    server
        .post("/api/v1/acp/checkout_sessions")
        .add_header("api-version", "2026-04-17")
        .add_header("idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(&json!({ "currency": "usd", "line_items": [{ "id": item }], "capabilities": {} }))
        .await
}

#[tokio::test]
async fn an_unknown_item_is_not_found_on_every_binding() {
    let server = server();

    let rest = server.get("/api/v1/catalog/items/NO-SUCH-SKU").await;
    rest.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(rest.json::<Value>()["code"], "ITEM_NOT_FOUND");

    let a2a = a2a_add(&server, "NO-SUCH-SKU").await;
    a2a.assert_status_ok();
    let reply: Value = a2a.json();
    assert!(reply.get("error").is_none(), "{reply:#}");
    let checkout = &reply["result"]["parts"][0]["data"]["a2a.ucp.checkout"];
    assert_eq!(checkout["ucp"]["status"], "error");
    assert_eq!(checkout["messages"][0]["code"], "not_found");

    let acp = acp_create(&server, "NO-SUCH-SKU").await;
    acp.assert_status(StatusCode::BAD_REQUEST);
    let error: Value = acp.json();
    assert_eq!(error["type"], "invalid_request");
    assert_eq!(error["code"], "not_found");
    assert!(error["message"].as_str().unwrap().contains("NO-SUCH-SKU"));
}

#[tokio::test]
async fn a_catalog_outage_is_unavailable_not_a_server_error() {
    let server = down_server();

    let rest = server.get("/api/v1/catalog/items/SKU-1").await;
    rest.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rest.json::<Value>()["code"], "CATALOG_UNAVAILABLE");

    let acp = acp_create(&server, "SKU-1").await;
    acp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(acp.json::<Value>()["type"], "service_unavailable");

    let a2a = a2a_add(&server, "SKU-1").await;
    let reply: Value = a2a.json();
    assert_ne!(
        reply["error"]["code"], -32603,
        "an outage is not an internal error: {reply:#}"
    );
}

#[tokio::test]
async fn catalog_failures_are_counted_by_kind() {
    let found = server();
    found.get("/api/v1/catalog/items/NO-SUCH-SKU").await;
    let down = down_server();
    down.get("/api/v1/catalog/items/SKU-1").await;
    let metrics = found.get("/metrics").await.text();
    for line in [
        r#"orchestrator_events_total{name="catalog_item_not_found_total"}"#,
        r#"orchestrator_events_total{name="catalog_unavailable_total"}"#,
    ] {
        assert!(metrics.contains(line), "missing {line}\n{metrics}");
    }
}
