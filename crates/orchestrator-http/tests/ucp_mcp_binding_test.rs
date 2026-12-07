//! The UCP MCP binding (`services/shopping/mcp.openrpc.json`, UCP `2026-08-25`)
//! served at the `dev.ucp.shopping` MCP endpoint, `/api/v1/ucp/mcp`.
//!
//! Tool definitions are checked against the vendored official OpenRPC file and
//! every tool result against the vendored official UCP response schemas.

mod common;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use common::ucp_schema::assert_valid;
use orchestrator_api::{AuthContext, AuthnResolver};
use orchestrator_core::UCP_LATEST_VERSION;
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

const ENDPOINT: &str = "/api/v1/ucp/mcp";
const PROFILE: &str = "https://platform.example/profiles/shopping-agent.json";

fn openrpc() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ucp/2026-08-25/services/shopping/mcp.openrpc.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("vendored OpenRPC")).unwrap()
}

fn facade() -> orchestrator_api::OrchestratorFacade {
    let catalog = MockCatalogProvider::default();
    catalog.add_item(CatalogItem {
        id: "SKU-1".to_string(),
        title: "Test Product".to_string(),
        price_minor: 1000,
        categories: Vec::new(),
    });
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

fn server() -> TestServer {
    server_with(|state| state)
}

fn server_with(configure: impl FnOnce(AppState) -> AppState) -> TestServer {
    TestServer::new(
        app::app()
            .with_state(configure(AppState::new(facade()).with_discovery_base_url(
                "https://orchestrator.example.com".to_string(),
            ))),
    )
}

/// Two bearer tokens, one per tenant.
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
            AppState::new(facade())
                .production_mode(true)
                .with_authn(Arc::new(TwoTenants)),
        ),
    )
}

fn meta() -> Value {
    json!({ "ucp-agent": { "profile": PROFILE } })
}

fn meta_with_key(key: &str) -> Value {
    json!({ "ucp-agent": { "profile": PROFILE }, "idempotency-key": key })
}

fn new_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn rpc(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

fn call(tool: &str, arguments: Value) -> Value {
    rpc(
        "tools/call",
        json!({ "name": tool, "arguments": arguments }),
    )
}

async fn post(server: &TestServer, body: Value, token: Option<&str>) -> TestResponse {
    let mut request = server.post(ENDPOINT).json(&body);
    if let Some(token) = token {
        request = request.add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
    }
    request.await
}

/// `result.structuredContent` of a successful tool call, after checking the
/// serialized copy in `content[]` says the same thing.
async fn tool(server: &TestServer, name: &str, arguments: Value) -> Value {
    tool_as(server, name, arguments, None).await
}

async fn tool_as(server: &TestServer, name: &str, arguments: Value, token: Option<&str>) -> Value {
    let response = post(server, call(name, arguments), token).await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body.get("error").is_none(), "{name} failed: {body:#}");
    let result = &body["result"];
    let structured = result["structuredContent"].clone();
    assert!(
        structured.is_object(),
        "{name} has structuredContent: {body:#}"
    );
    let text = result["content"][0]["text"].as_str().expect("text content");
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap(),
        structured,
        "content[] carries the same payload"
    );
    structured
}

fn checkout_body(quantity: u64) -> Value {
    json!({
        "merchant_id": "m1",
        "currency": "USD",
        "line_items": [{ "item": { "id": "SKU-1" }, "quantity": quantity }],
    })
}

fn payment() -> Value {
    json!({
        "payment": {
            "instruments": [{
                "id": "pi_1",
                "handler_id": "card",
                "type": "card",
                "credential": { "type": "token", "token": "tok_visa" }
            }]
        }
    })
}

fn resolve_meta(schema: &Value, meta: &Value) -> Value {
    match schema {
        Value::Object(map) if map.get("$ref") == Some(&json!("#/components/schemas/meta")) => {
            meta.clone()
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), resolve_meta(v, meta)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| resolve_meta(v, meta)).collect()),
        other => other.clone(),
    }
}

const SERVED_TOOLS: &[&str] = &[
    "search_catalog",
    "lookup_catalog",
    "get_product",
    "create_checkout",
    "get_checkout",
    "update_checkout",
    "complete_checkout",
    "cancel_checkout",
    "create_cart",
    "get_cart",
    "update_cart",
    "cancel_cart",
    "get_order",
];

#[tokio::test]
async fn tools_list_matches_the_openrpc_methods_and_param_schemas() {
    let spec = openrpc();
    let meta = spec["components"]["schemas"]["meta"].clone();
    let body: Value = post(&server(), rpc("tools/list", json!({})), None)
        .await
        .json();
    let tools = body["result"]["tools"].as_array().expect("tools[]");
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), spec["methods"].as_array().unwrap().len());
    for required in SERVED_TOOLS {
        assert!(names.contains(required), "tools/list lists {required}");
    }

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let method = spec["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap_or_else(|| panic!("{name} is a UCP OpenRPC method"));
        let description = method.get("description").unwrap_or(&method["summary"]);
        assert_eq!(&tool["description"], description, "{name} description");

        let input = &tool["inputSchema"];
        assert_eq!(input["type"], "object", "{name} inputSchema is an object");
        let params = method["params"].as_array().unwrap();
        let expected_props: serde_json::Map<String, Value> = params
            .iter()
            .map(|p| {
                (
                    p["name"].as_str().unwrap().to_string(),
                    resolve_meta(&p["schema"], &meta),
                )
            })
            .collect();
        assert_eq!(
            input["properties"],
            Value::Object(expected_props),
            "{name} parameters match the OpenRPC params"
        );
        let expected_required: Vec<&str> = params
            .iter()
            .filter(|p| p["required"] == true)
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        let required: Vec<&str> = input["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(required, expected_required, "{name} required params");

        let output = &tool["outputSchema"];
        assert_eq!(output["type"], "object", "{name} declares an outputSchema");
        assert!(
            output.get("oneOf").is_some() || output.get("$ref").is_some(),
            "{name} outputSchema references the UCP result schema"
        );
    }
}

#[tokio::test]
async fn initialize_ping_and_notifications_follow_mcp() {
    let server = server();
    let init: Value = post(
        &server,
        rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "agent", "version": "1" }
            }),
        ),
        None,
    )
    .await
    .json();
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(init["result"]["serverInfo"]["name"].is_string());

    let pong: Value = post(&server, rpc("ping", json!({})), None).await.json();
    assert_eq!(pong["result"], json!({}));

    let notified = server
        .post(ENDPOINT)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    notified.assert_status(StatusCode::ACCEPTED);

    let unknown: Value = post(&server, rpc("resources/subscribe", json!({})), None)
        .await
        .json();
    assert_eq!(unknown["error"]["code"], -32601);

    let unsupported = server
        .post(ENDPOINT)
        .add_header(
            HeaderName::from_static("mcp-protocol-version"),
            HeaderValue::from_static("1999-01-01"),
        )
        .json(&rpc("tools/list", json!({})))
        .await;
    unsupported.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = unsupported.json();
    // MCP 2026-07-28 UnsupportedProtocolVersionError.
    assert_eq!(body["error"]["code"], -32022);
    assert!(body["error"]["data"]["supported"].is_array());
}

#[tokio::test]
async fn checkout_lifecycle_returns_ucp_checkouts_and_an_order() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout",
        json!({ "meta": meta(), "checkout": checkout_body(1) }),
    )
    .await;
    assert_valid("shopping/checkout.json", &created);
    assert_eq!(created["ucp"]["version"], UCP_LATEST_VERSION);
    assert!(created["ucp"]["capabilities"]["dev.ucp.shopping.checkout"].is_array());
    assert_eq!(created["status"], "ready_for_complete");
    let id = created["id"].as_str().unwrap().to_string();
    let line_id = created["line_items"][0]["id"].as_str().unwrap().to_string();

    let fetched = tool(&server, "get_checkout", json!({ "meta": meta(), "id": id })).await;
    assert_valid("shopping/checkout.json", &fetched);
    assert_eq!(fetched["id"], id);

    let updated = tool(
        &server,
        "update_checkout",
        json!({
            "meta": meta(),
            "id": id,
            "checkout": {
                "currency": "USD",
                "line_items": [{ "id": line_id, "item": { "id": "SKU-1" }, "quantity": 3 }]
            }
        }),
    )
    .await;
    assert_valid("shopping/checkout.json", &updated);
    assert_eq!(updated["line_items"][0]["quantity"], 3);

    let key = new_key();
    let completed = tool(
        &server,
        "complete_checkout",
        json!({ "meta": meta_with_key(&key), "id": id, "checkout": payment() }),
    )
    .await;
    assert_valid("shopping/checkout.json", &completed);
    assert_eq!(completed["status"], "completed");
    let order_id = completed["order"]["id"]
        .as_str()
        .expect("order.id")
        .to_string();
    assert!(completed["order"]["permalink_url"].is_string());

    // A retry with the same key replays the outcome instead of charging twice.
    let replayed = tool(
        &server,
        "complete_checkout",
        json!({ "meta": meta_with_key(&key), "id": id, "checkout": payment() }),
    )
    .await;
    assert_eq!(replayed["order"]["id"], order_id);

    let order = tool(
        &server,
        "get_order",
        json!({ "meta": meta(), "id": order_id }),
    )
    .await;
    assert_valid("shopping/order.json", &order);
    assert_eq!(order["checkout_id"], id);
}

#[tokio::test]
async fn cart_lifecycle_returns_ucp_carts() {
    let server = server();
    let cart = tool(
        &server,
        "create_cart",
        json!({ "meta": meta(), "cart": checkout_body(2) }),
    )
    .await;
    assert_valid("shopping/cart.json", &cart);
    assert!(cart["ucp"]["capabilities"]["dev.ucp.shopping.cart"].is_array());
    let id = cart["id"].as_str().unwrap().to_string();
    let line_id = cart["line_items"][0]["id"].as_str().unwrap().to_string();

    let fetched = tool(&server, "get_cart", json!({ "meta": meta(), "id": id })).await;
    assert_valid("shopping/cart.json", &fetched);

    let updated = tool(
        &server,
        "update_cart",
        json!({
            "meta": meta(),
            "id": id,
            "cart": {
                "currency": "USD",
                "line_items": [{ "id": line_id, "item": { "id": "SKU-1" }, "quantity": 1 }]
            }
        }),
    )
    .await;
    assert_valid("shopping/cart.json", &updated);
    assert_eq!(updated["line_items"][0]["quantity"], 1);

    let key = new_key();
    let canceled = tool(
        &server,
        "cancel_cart",
        json!({ "meta": meta_with_key(&key), "id": id }),
    )
    .await;
    assert_valid("shopping/cart.json", &canceled);
    assert_eq!(canceled["status"], "canceled");

    // Retrying the cancel is safe and yields the same canceled cart.
    let again = tool(
        &server,
        "cancel_cart",
        json!({ "meta": meta_with_key(&key), "id": id }),
    )
    .await;
    assert_eq!(again["status"], "canceled");
}

#[tokio::test]
async fn cancel_checkout_is_idempotent_and_needs_a_key() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout",
        json!({ "meta": meta(), "checkout": checkout_body(1) }),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();

    let missing: Value = post(
        &server,
        call("cancel_checkout", json!({ "meta": meta(), "id": id })),
        None,
    )
    .await
    .json();
    assert_eq!(missing["error"]["code"], -32602, "{missing:#}");

    let key = new_key();
    let canceled = tool(
        &server,
        "cancel_checkout",
        json!({ "meta": meta_with_key(&key), "id": id }),
    )
    .await;
    assert_valid("shopping/checkout.json", &canceled);
    assert_eq!(canceled["status"], "canceled");
    let again = tool(
        &server,
        "cancel_checkout",
        json!({ "meta": meta_with_key(&key), "id": id }),
    )
    .await;
    assert_eq!(again["status"], "canceled");
}

#[tokio::test]
async fn complete_checkout_needs_a_uuid_idempotency_key() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout",
        json!({ "meta": meta(), "checkout": checkout_body(1) }),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();
    for meta in [meta(), meta_with_key("not-a-uuid")] {
        let body: Value = post(
            &server,
            call(
                "complete_checkout",
                json!({ "meta": meta, "id": id, "checkout": payment() }),
            ),
            None,
        )
        .await
        .json();
        assert_eq!(body["error"]["code"], -32602, "{body:#}");
    }
}

#[tokio::test]
async fn reusing_a_key_for_another_checkout_is_a_conflict() {
    let server = server();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let created = tool(
            &server,
            "create_checkout",
            json!({ "meta": meta(), "checkout": checkout_body(1) }),
        )
        .await;
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    let key = new_key();
    tool(
        &server,
        "complete_checkout",
        json!({ "meta": meta_with_key(&key), "id": ids[0], "checkout": payment() }),
    )
    .await;
    let response = post(
        &server,
        call(
            "complete_checkout",
            json!({ "meta": meta_with_key(&key), "id": ids[1], "checkout": payment() }),
        ),
        None,
    )
    .await;
    response.assert_status(StatusCode::CONFLICT);
    let body: Value = response.json();
    assert_eq!(body["error"]["code"], -32000, "{body:#}");
}

#[tokio::test]
async fn a_missing_platform_profile_is_a_discovery_error() {
    let response = post(
        &server(),
        call("create_cart", json!({ "cart": checkout_body(1) })),
        None,
    )
    .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = response.json();
    assert_eq!(body["error"]["code"], -32001, "{body:#}");
    assert_eq!(body["error"]["data"]["code"], "invalid_profile_url");

    let not_a_url = post(
        &server(),
        call(
            "create_cart",
            json!({ "meta": { "ucp-agent": { "profile": "nope" } }, "cart": checkout_body(1) }),
        ),
        None,
    )
    .await;
    let body: Value = not_a_url.json();
    assert_eq!(body["error"]["data"]["code"], "invalid_profile_url");
}

#[tokio::test]
async fn an_unknown_resource_is_a_ucp_error_response() {
    let server = server();
    for (name, id) in [
        ("get_checkout", uuid::Uuid::new_v4().to_string()),
        ("get_cart", "no-such-cart".to_string()),
        ("get_order", "no-such-order".to_string()),
    ] {
        let error = tool(&server, name, json!({ "meta": meta(), "id": id })).await;
        assert_valid("common/types/error_response.json", &error);
        assert_eq!(error["ucp"]["status"], "error");
        assert_eq!(error["messages"][0]["code"], "not_found", "{name}");
        assert_eq!(error["messages"][0]["severity"], "unrecoverable");
    }
}

#[tokio::test]
async fn arguments_that_break_the_binding_are_invalid_params() {
    let server = server();
    let no_id: Value = post(&server, call("get_cart", json!({ "meta": meta() })), None)
        .await
        .json();
    assert_eq!(no_id["error"]["code"], -32602);

    let unknown: Value = post(&server, call("add_item", json!({ "meta": meta() })), None)
        .await
        .json();
    assert_eq!(unknown["error"]["code"], -32602);
}

#[tokio::test]
async fn another_tenants_cart_checkout_and_order_are_refused() {
    let server = two_tenant_server();
    let cart = tool_as(
        &server,
        "create_cart",
        json!({ "meta": meta(), "cart": checkout_body(1) }),
        Some("token-a"),
    )
    .await;
    let cart_id = cart["id"].as_str().unwrap().to_string();
    let checkout = tool_as(
        &server,
        "create_checkout",
        json!({ "meta": meta(), "checkout": checkout_body(1) }),
        Some("token-a"),
    )
    .await;
    let checkout_id = checkout["id"].as_str().unwrap().to_string();

    let refused = [
        call("get_cart", json!({ "meta": meta(), "id": cart_id })),
        call(
            "update_cart",
            json!({ "meta": meta(), "id": cart_id, "cart": { "currency": "USD", "line_items": [] } }),
        ),
        call(
            "cancel_cart",
            json!({ "meta": meta_with_key(&new_key()), "id": cart_id }),
        ),
        call("get_checkout", json!({ "meta": meta(), "id": checkout_id })),
        call(
            "cancel_checkout",
            json!({ "meta": meta_with_key(&new_key()), "id": checkout_id }),
        ),
        call(
            "complete_checkout",
            json!({ "meta": meta_with_key(&new_key()), "id": checkout_id, "checkout": payment() }),
        ),
    ];
    for request in refused {
        let response = post(&server, request.clone(), Some("token-b")).await;
        response.assert_status(StatusCode::FORBIDDEN);
        let body: Value = response.json();
        assert_eq!(body["error"]["code"], -32000, "{request}: {body:#}");
        assert_eq!(
            body["error"]["data"]["code"], "TENANT_MISMATCH",
            "{request}"
        );
    }

    let completed = tool_as(
        &server,
        "complete_checkout",
        json!({ "meta": meta_with_key(&new_key()), "id": checkout_id, "checkout": payment() }),
        Some("token-a"),
    )
    .await;
    let order_id = completed["order"]["id"].as_str().unwrap().to_string();
    let response = post(
        &server,
        call("get_order", json!({ "meta": meta(), "id": order_id })),
        Some("token-b"),
    )
    .await;
    response.assert_status(StatusCode::FORBIDDEN);
    let body: Value = response.json();
    assert_eq!(body["error"]["code"], -32000);
}

#[tokio::test]
async fn a_caller_without_credentials_gets_a_json_rpc_401() {
    let response = post(&two_tenant_server(), rpc("tools/list", json!({})), None).await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    let body: Value = response.json();
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["error"]["code"], -32000);
}

#[tokio::test]
async fn discovery_lists_the_mcp_transport_under_dev_ucp_shopping() {
    let server = server();
    let profile: Value = server.get("/.well-known/ucp").await.json();
    let shopping = profile["ucp"]["services"]["dev.ucp.shopping"]
        .as_array()
        .unwrap();
    let mcp = shopping
        .iter()
        .find(|binding| binding["transport"] == "mcp")
        .expect("an mcp binding under dev.ucp.shopping");
    assert_eq!(mcp["version"], UCP_LATEST_VERSION);
    assert_eq!(
        mcp["schema"],
        format!("https://ucp.dev/{UCP_LATEST_VERSION}/services/shopping/mcp.openrpc.json")
    );
    assert_eq!(
        mcp["spec"],
        format!("https://ucp.dev/{UCP_LATEST_VERSION}/specification/overview")
    );
    assert_eq!(
        mcp["endpoint"],
        format!("https://orchestrator.example.com{ENDPOINT}")
    );
    assert_valid("profile.json#/$defs/business_schema", &profile);

    // The advertised endpoint is the one that answers UCP tool calls.
    let path = mcp["endpoint"]
        .as_str()
        .unwrap()
        .trim_start_matches("https://orchestrator.example.com");
    let listed: Value = server
        .post(path)
        .json(&rpc("tools/list", json!({})))
        .await
        .json();
    assert!(listed["result"]["tools"].is_array());
}

#[tokio::test]
async fn the_native_mcp_server_keeps_its_own_tools() {
    let body: Value = server()
        .post("/api/v1/mcp/message")
        .json(&rpc("tools/list", json!({})))
        .await
        .json();
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"add_item"));
    assert!(names.contains(&"execute_checkout"));
}

#[tokio::test]
async fn tool_calls_are_counted_timed_and_errors_labelled_by_kind() {
    let server = server();
    tool(
        &server,
        "create_cart",
        json!({ "meta": meta(), "cart": checkout_body(1) }),
    )
    .await;
    tool(
        &server,
        "get_cart",
        json!({ "meta": meta(), "id": "no-such-cart" }),
    )
    .await;
    let metrics = server.get("/metrics").await.text();
    assert!(
        metrics.contains(
            r#"orchestrator_operation_calls_total{operation="ucp_mcp_create_cart",status="success"}"#
        ),
        "{metrics}"
    );
    assert!(metrics.contains(
        r#"orchestrator_operation_calls_total{operation="ucp_mcp_get_cart",status="not_found"}"#
    ));
    assert!(metrics.contains(
        r#"orchestrator_operation_latency_seconds_count{operation="ucp_mcp_create_cart",status="success"}"#
    ));
}

#[tokio::test]
async fn a_default_merchant_lets_platforms_omit_merchant_id() {
    let without_merchant = json!({
        "currency": "USD",
        "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }],
    });

    // Neither a body merchant_id nor UCP_DEFAULT_MERCHANT_ID: a clear error.
    let refused = tool(
        &server(),
        "create_checkout",
        json!({ "meta": meta(), "checkout": without_merchant }),
    )
    .await;
    assert_valid("common/types/error_response.json", &refused);
    assert_eq!(refused["messages"][0]["code"], "merchant_required");
    assert!(refused["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("UCP_DEFAULT_MERCHANT_ID"));

    let configured = server_with(|state| state.with_default_merchant_id("m-default".to_string()));
    let checkout = tool(
        &configured,
        "create_checkout",
        json!({ "meta": meta(), "checkout": without_merchant }),
    )
    .await;
    assert_valid("shopping/checkout.json", &checkout);
    let cart = tool(
        &configured,
        "create_cart",
        json!({ "meta": meta(), "cart": without_merchant }),
    )
    .await;
    assert_valid("shopping/cart.json", &cart);

    // The REST binding shares the setting and the error.
    let rest = server()
        .post("/api/v1/ucp/carts")
        .json(&without_merchant)
        .await;
    rest.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(rest.json::<Value>()["code"], "MERCHANT_REQUIRED");
    configured
        .post("/api/v1/ucp/checkout-sessions")
        .json(&without_merchant)
        .await
        .assert_status_ok();
}

fn price_currency(product: &Value) -> &Value {
    &product["variants"][0]["price"]["currency"]
}

#[tokio::test]
async fn search_catalog_returns_ucp_products_priced_in_the_request_or_configured_currency() {
    let configured = server_with(|state| state.with_catalog_currency("USD".to_string()));
    let found = tool(
        &configured,
        "search_catalog",
        json!({ "meta": meta(), "catalog": { "query": "test" } }),
    )
    .await;
    assert_valid(
        "shopping/catalog_search.json#/$defs/search_response",
        &found,
    );
    let product = &found["products"][0];
    assert_eq!(product["id"], "SKU-1");
    assert_eq!(product["title"], "Test Product");
    assert_eq!(product["variants"][0]["price"]["amount"], 1000);
    assert_eq!(price_currency(product), "USD");
    assert_eq!(product["price_range"]["min"]["amount"], 1000);
    assert!(found["ucp"]["capabilities"]["dev.ucp.shopping.catalog.search"].is_array());

    // The request's context.currency wins over the configured currency.
    let in_eur = tool(
        &configured,
        "search_catalog",
        json!({ "meta": meta(), "catalog": { "query": "test", "context": { "currency": "EUR" } } }),
    )
    .await;
    assert_valid(
        "shopping/catalog_search.json#/$defs/search_response",
        &in_eur,
    );
    assert_eq!(price_currency(&in_eur["products"][0]), "EUR");

    // context.currency alone is enough.
    let unconfigured = server();
    let from_context = tool(
        &unconfigured,
        "search_catalog",
        json!({ "meta": meta(), "catalog": { "context": { "currency": "GBP" } } }),
    )
    .await;
    assert_eq!(price_currency(&from_context["products"][0]), "GBP");

    // Neither: a UCP error response that says how to fix it.
    let refused = tool(
        &unconfigured,
        "search_catalog",
        json!({ "meta": meta(), "catalog": { "query": "test" } }),
    )
    .await;
    assert_valid("common/types/error_response.json", &refused);
    assert_eq!(refused["messages"][0]["code"], "currency_required");
    assert!(refused["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("UCP_CATALOG_CURRENCY"));
}

#[tokio::test]
async fn lookup_catalog_correlates_inputs_and_reports_misses() {
    let server = server_with(|state| state.with_catalog_currency("USD".to_string()));
    let found = tool(
        &server,
        "lookup_catalog",
        json!({ "meta": meta(), "catalog": { "ids": ["SKU-1", "SKU-MISSING"] } }),
    )
    .await;
    assert_valid(
        "shopping/catalog_lookup.json#/$defs/lookup_response",
        &found,
    );
    assert_eq!(found["products"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["products"][0]["variants"][0]["inputs"],
        json!([{ "id": "SKU-1", "match": "exact" }])
    );
    let miss = &found["messages"][0];
    assert_eq!(miss["type"], "warning");
    assert_eq!(miss["code"], "not_found");
    assert!(miss["content"].as_str().unwrap().contains("SKU-MISSING"));
}

#[tokio::test]
async fn get_product_returns_one_product_or_not_found() {
    let server = server_with(|state| state.with_catalog_currency("USD".to_string()));
    let found = tool(
        &server,
        "get_product",
        json!({ "meta": meta(), "catalog": { "id": "SKU-1" } }),
    )
    .await;
    assert_valid(
        "shopping/catalog_lookup.json#/$defs/get_product_response",
        &found,
    );
    assert_eq!(found["product"]["id"], "SKU-1");
    assert_eq!(price_currency(&found["product"]), "USD");

    let missing = tool(
        &server,
        "get_product",
        json!({ "meta": meta(), "catalog": { "id": "SKU-MISSING" } }),
    )
    .await;
    assert_valid("common/types/error_response.json", &missing);
    assert_eq!(missing["messages"][0]["code"], "not_found");
}
