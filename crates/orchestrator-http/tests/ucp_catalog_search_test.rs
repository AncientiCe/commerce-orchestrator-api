//! UCP catalog search `filters` and `pagination` (UCP `2026-08-25`
//! `catalog_search.json`, `search_filters.json`, `pagination.json`), on the
//! REST binding (`POST /api/v1/ucp/catalog/search`) and the MCP binding
//! (`search_catalog` at `/api/v1/ucp/mcp`).

mod common;

use axum_test::TestServer;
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
const SEARCH_RESPONSE: &str = "shopping/catalog_search.json#/$defs/search_response";

/// Twelve items: `item-01` .. `item-12`, priced 100 .. 1200, the odd ones
/// in `Apparel`, every third in `Gifts`, `item-12` in no category.
fn catalog() -> MockCatalogProvider {
    let catalog = MockCatalogProvider::default();
    for n in 1..=12_i64 {
        let mut categories = Vec::new();
        if n % 2 == 1 {
            categories.push("Apparel".to_string());
        }
        if n % 3 == 0 && n != 12 {
            categories.push("Gifts".to_string());
        }
        catalog.add_item(CatalogItem {
            id: format!("item-{n:02}"),
            title: format!("Product {n}"),
            price_minor: n * 100,
            categories,
        });
    }
    catalog
}

fn server() -> TestServer {
    let facade = orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog()),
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
                .with_catalog_currency("USD".to_string()),
        ),
    )
}

/// `search_catalog` over MCP: `Ok(structuredContent)` or `Err(error)`.
async fn mcp_search(server: &TestServer, catalog: Value) -> Result<Value, Value> {
    let body: Value = server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "search_catalog",
                "arguments": { "meta": { "ucp-agent": { "profile": PROFILE } }, "catalog": catalog }
            }
        }))
        .await
        .json();
    match body.get("error") {
        Some(error) => Err(error.clone()),
        None => Ok(body["result"]["structuredContent"].clone()),
    }
}

fn ids(response: &Value) -> Vec<String> {
    response["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect()
}

// --- MCP ----------------------------------------------------------------------

#[tokio::test]
async fn without_a_limit_a_page_holds_ten_products_and_points_at_the_next() {
    let server = server();
    let first = mcp_search(&server, json!({})).await.unwrap();
    assert_valid(SEARCH_RESPONSE, &first);
    assert_eq!(ids(&first).len(), 10);
    assert_eq!(first["pagination"]["has_next_page"], true);
    assert_eq!(first["pagination"]["total_count"], 12);
    let cursor = first["pagination"]["cursor"].as_str().unwrap();

    let second = mcp_search(&server, json!({ "pagination": { "cursor": cursor } }))
        .await
        .unwrap();
    assert_valid(SEARCH_RESPONSE, &second);
    assert_eq!(ids(&second), ["item-11", "item-12"]);
    assert_eq!(second["pagination"]["has_next_page"], false);
    assert!(second["pagination"].get("cursor").is_none());
}

#[tokio::test]
async fn pages_follow_the_cursor_until_the_last_one() {
    let server = server();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut pagination = json!({ "limit": 5 });
        if let Some(cursor) = &cursor {
            pagination["cursor"] = json!(cursor);
        }
        let page = mcp_search(&server, json!({ "pagination": pagination }))
            .await
            .unwrap();
        assert_valid(SEARCH_RESPONSE, &page);
        pages += 1;
        seen.extend(ids(&page));
        if page["pagination"]["has_next_page"] == false {
            break;
        }
        cursor = Some(page["pagination"]["cursor"].as_str().unwrap().to_string());
    }
    assert_eq!(pages, 3);
    let expected: Vec<String> = (1..=12).map(|n| format!("item-{n:02}")).collect();
    assert_eq!(seen, expected, "every product once, in order");
}

#[tokio::test]
async fn a_large_limit_is_capped() {
    let server = server();
    let page = mcp_search(&server, json!({ "pagination": { "limit": 1000 } }))
        .await
        .unwrap();
    assert_valid(SEARCH_RESPONSE, &page);
    assert_eq!(ids(&page).len(), 12);
    assert_eq!(page["pagination"]["has_next_page"], false);
}

#[tokio::test]
async fn filters_narrow_by_price_and_category() {
    let server = server();
    let priced = mcp_search(
        &server,
        json!({ "filters": { "price": { "min": 300, "max": 500 } } }),
    )
    .await
    .unwrap();
    assert_valid(SEARCH_RESPONSE, &priced);
    assert_eq!(ids(&priced), ["item-03", "item-04", "item-05"]);
    assert_eq!(priced["pagination"]["total_count"], 3);

    // Categories match any listed value; filters combine with AND.
    let gifts_or_apparel = mcp_search(
        &server,
        json!({ "filters": { "categories": ["Gifts", "Apparel"], "price": { "max": 600 } } }),
    )
    .await
    .unwrap();
    assert_eq!(
        ids(&gifts_or_apparel),
        ["item-01", "item-03", "item-05", "item-06"]
    );

    // The query still applies, and products show their categories.
    let queried = mcp_search(
        &server,
        json!({ "query": "Product 9", "filters": { "categories": ["Gifts"] } }),
    )
    .await
    .unwrap();
    assert_valid(SEARCH_RESPONSE, &queried);
    assert_eq!(ids(&queried), ["item-09"]);
    assert_eq!(
        queried["products"][0]["categories"],
        json!([{ "value": "Apparel" }, { "value": "Gifts" }])
    );
}

#[tokio::test]
async fn bad_pagination_is_invalid_params() {
    let server = server();
    for catalog in [
        json!({ "pagination": { "limit": 0 } }),
        json!({ "pagination": { "cursor": "not-a-cursor" } }),
    ] {
        let error = mcp_search(&server, catalog.clone()).await.unwrap_err();
        assert_eq!(error["code"], -32602, "{catalog}: {error}");
    }

    // A cursor only continues the search it came from.
    let first = mcp_search(&server, json!({ "pagination": { "limit": 2 } }))
        .await
        .unwrap();
    let cursor = first["pagination"]["cursor"].as_str().unwrap();
    let error = mcp_search(
        &server,
        json!({ "query": "Product 1", "pagination": { "cursor": cursor } }),
    )
    .await
    .unwrap_err();
    assert_eq!(error["code"], -32602);
}

// --- REST ---------------------------------------------------------------------

#[tokio::test]
async fn rest_search_pages_and_filters_the_same_way() {
    let server = server();
    let first = server
        .post("/api/v1/ucp/catalog/search")
        .json(&json!({ "filters": { "categories": ["Apparel"] }, "pagination": { "limit": 4 } }))
        .await;
    first.assert_status_ok();
    let first: Value = first.json();
    assert_eq!(ids(&first), ["item-01", "item-03", "item-05", "item-07"]);
    assert_eq!(first["products"][0]["categories"], json!(["Apparel"]));
    assert_eq!(first["pagination"]["has_next_page"], true);
    assert_eq!(first["pagination"]["total_count"], 6);

    let second: Value = server
        .post("/api/v1/ucp/catalog/search")
        .json(&json!({
            "filters": { "categories": ["Apparel"] },
            "pagination": { "limit": 4, "cursor": first["pagination"]["cursor"] }
        }))
        .await
        .json();
    assert_eq!(ids(&second), ["item-09", "item-11"]);
    assert_eq!(second["pagination"]["has_next_page"], false);

    let refused = server
        .post("/api/v1/ucp/catalog/search")
        .json(&json!({ "pagination": { "cursor": "not-a-cursor" } }))
        .await;
    refused.assert_status_bad_request();
    assert_eq!(refused.json::<Value>()["code"], "INVALID_CURSOR");
}

#[tokio::test]
async fn searches_are_counted_with_their_paging() {
    let server = server();
    mcp_search(&server, json!({ "pagination": { "limit": 2 } }))
        .await
        .unwrap();
    mcp_search(&server, json!({ "pagination": { "cursor": "nope" } }))
        .await
        .unwrap_err();
    let metrics = server.get("/metrics").await.text();
    for line in [
        r#"orchestrator_events_total{name="ucp_catalog_search_next_page_total"}"#,
        r#"orchestrator_events_total{name="ucp_catalog_search_invalid_cursor_total"}"#,
    ] {
        assert!(metrics.contains(line), "missing {line}\n{metrics}");
    }
}
