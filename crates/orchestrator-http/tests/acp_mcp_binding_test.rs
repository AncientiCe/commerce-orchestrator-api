//! ACP's MCP transport binding (`spec/2026-04-17/openrpc/openrpc.agentic_checkout.json`)
//! served at `/api/v1/acp/mcp`.
//!
//! Tool definitions are checked against the vendored official OpenRPC file,
//! and every result and error against the vendored ACP `2026-04-17` JSON
//! Schema bundle.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use orchestrator_api::{AuthContext, AuthnResolver};
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

const ENDPOINT: &str = "/api/v1/acp/mcp";
const API_VERSION: &str = "2026-04-17";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/acp/2026-04-17");

fn fixture(path: &str) -> Value {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{path}")).expect("vendored ACP file");
    serde_json::from_str(&text).unwrap()
}

fn openrpc() -> Value {
    fixture("openrpc/openrpc.agentic_checkout.json")
}

/// Panic with every violation when `instance` does not match `$defs/<name>` of
/// the vendored ACP schema bundle.
fn assert_acp_valid(name: &str, instance: &Value) {
    let bundle = fixture("json-schema/schema.agentic_checkout.json");
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": format!("#/$defs/{name}"),
        "$defs": bundle["$defs"],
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
    catalog.add_item(CatalogItem {
        id: "SKU-1".to_string(),
        title: "Test Product".to_string(),
        price_minor: 1000,
        categories: Vec::new(),
    });
    catalog.add_item(CatalogItem {
        id: "SKU-2".to_string(),
        title: "Other Product".to_string(),
        price_minor: 250,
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

fn base_state() -> AppState {
    AppState::new(facade()).with_discovery_base_url("https://orchestrator.example.com".to_string())
}

/// A deployment with a default merchant, as ACP payloads carry none.
fn server() -> TestServer {
    TestServer::new(app::app().with_state(base_state().with_default_merchant_id("m-1".to_string())))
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
            base_state()
                .with_default_merchant_id("m-1".to_string())
                .production_mode(true)
                .with_authn(Arc::new(TwoTenants)),
        ),
    )
}

fn meta() -> Value {
    json!({ "api_version": API_VERSION })
}

fn meta_with_key(key: &str) -> Value {
    json!({ "api_version": API_VERSION, "idempotency_key": key })
}

fn create_payload(items: &[&str]) -> Value {
    let line_items: Vec<Value> = items.iter().map(|id| json!({ "id": id })).collect();
    json!({ "currency": "usd", "line_items": line_items, "capabilities": {} })
}

fn complete_payload() -> Value {
    json!({
        "buyer": { "first_name": "Ada", "last_name": "Lovelace", "email": "ada@example.com" },
        "payment_data": {
            "handler_id": "card_tokenized",
            "instrument": { "type": "card", "credential": { "type": "spt", "token": "tok_visa" } }
        }
    })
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

/// The ACP payload of a successful tool call, after checking the MCP views of
/// it (`structuredContent`, `content[0].text`) say the same thing.
async fn tool_as(server: &TestServer, name: &str, arguments: Value, token: Option<&str>) -> Value {
    let response = post(server, call(name, arguments), token).await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body.get("error").is_none(), "{name} failed: {body:#}");
    let mut result = body["result"].clone();
    let structured = result["structuredContent"].clone();
    let text = result["content"][0]["text"]
        .as_str()
        .expect("content[0].text");
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), structured);
    let object = result.as_object_mut().unwrap();
    object.remove("structuredContent");
    object.remove("content");
    assert_eq!(
        result, structured,
        "{name}: result carries the ACP object as-is"
    );
    structured
}

async fn tool(server: &TestServer, name: &str, arguments: Value) -> Value {
    tool_as(server, name, arguments, None).await
}

/// `error` of a failed tool call; ACP errors are JSON-RPC errors.
async fn tool_error_as(
    server: &TestServer,
    name: &str,
    arguments: Value,
    token: Option<&str>,
) -> Value {
    let response = post(server, call(name, arguments), token).await;
    let body: Value = response.json();
    assert!(body.get("result").is_none(), "{name} should fail: {body:#}");
    body["error"].clone()
}

async fn tool_error(server: &TestServer, name: &str, arguments: Value) -> Value {
    tool_error_as(server, name, arguments, None).await
}

/// An ACP error: JSON-RPC `-32000` with the ACP `Error` object in `data`.
fn assert_acp_error(error: &Value, kind: &str, code: &str) {
    assert_eq!(error["code"], -32000, "{error:#}");
    assert_acp_valid("Error", &error["data"]);
    assert_eq!(error["data"]["type"], kind, "{error:#}");
    assert_eq!(error["data"]["code"], code, "{error:#}");
    assert_eq!(error["message"], error["data"]["message"]);
}

// --- tools/list -------------------------------------------------------------

#[tokio::test]
async fn tools_list_matches_the_openrpc_methods_with_bundled_schemas() {
    let spec = openrpc();
    let methods = spec["methods"].as_array().unwrap();
    let body: Value = post(&server(), rpc("tools/list", json!({})), None)
        .await
        .json();
    let tools = body["result"]["tools"].as_array().expect("tools[]");
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let expected: BTreeSet<&str> = methods
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, expected, "exactly the five ACP checkout tools");

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let method = methods.iter().find(|m| m["name"] == name).unwrap();
        assert_eq!(tool["description"], method["description"], "{name}");
        assert_eq!(tool["title"], method["summary"], "{name}");

        let input = &tool["inputSchema"];
        assert_eq!(input["type"], "object");
        let params = method["params"].as_array().unwrap();
        let props: BTreeSet<&str> = input["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected_props: BTreeSet<&str> =
            params.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(props, expected_props, "{name} params");
        let required: BTreeSet<&str> = input["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        let expected_required: BTreeSet<&str> = params
            .iter()
            .filter(|p| p["required"] == true)
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(required, expected_required, "{name} required params");
        assert_eq!(
            input["properties"]["meta"], spec["components"]["schemas"]["meta"],
            "{name} meta is the OpenRPC meta schema"
        );
        assert_eq!(tool["outputSchema"]["type"], "object", "{name}");

        // Every reference is bundled: nothing points outside the tool.
        let text = tool.to_string();
        assert!(
            !text.contains("../json-schema"),
            "{name} has unbundled refs"
        );
        for schema in [input, &tool["outputSchema"]] {
            jsonschema::validator_for(schema)
                .unwrap_or_else(|e| panic!("{name} schema compiles on its own: {e}"));
        }
    }
}

#[tokio::test]
async fn the_input_schemas_accept_the_official_examples() {
    let examples: Value = serde_json::from_str(include_str!(
        "fixtures/acp/2026-04-17/examples.mcp.agentic_checkout.json"
    ))
    .unwrap();
    let body: Value = post(&server(), rpc("tools/list", json!({})), None)
        .await
        .json();
    for tool in body["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let request = &examples[format!("{name}_request")]["params"]["arguments"];
        let validator = jsonschema::validator_for(&tool["inputSchema"]).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(request)
            // Two 2026-04-17 examples predate the normative schema, which wins:
            // update nests `selected_fulfillment_options[].shipping.{option_id,
            // item_ids}` (the schema has them flat), and complete sends
            // `instrument.token` (the schema wants `instrument.type` and
            // `instrument.credential`). Every other part must validate.
            .filter(|e| {
                let path = e.instance_path().as_str().to_string();
                !(name == "update_checkout_session"
                    && path.starts_with("/payload/selected_fulfillment_options/0")
                    || name == "complete_checkout_session"
                        && path == "/payload/payment_data/instrument")
            })
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name} example: {errors:?}");
    }
}

// --- checkout lifecycle -----------------------------------------------------

#[tokio::test]
async fn checkout_lifecycle_returns_acp_sessions_and_an_order() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1", "SKU-1"]) }),
    )
    .await;
    assert_acp_valid("CheckoutSession", &created);
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["status"], "ready_for_payment");
    assert_eq!(created["protocol"]["version"], API_VERSION);
    assert_eq!(created["line_items"][0]["item"]["id"], "SKU-1");
    assert_eq!(created["line_items"][0]["quantity"], 2);
    let total = created["totals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["type"] == "total")
        .expect("a total line");
    assert!(total["amount"].as_i64().unwrap() >= 2000);

    let fetched = tool(
        &server,
        "get_checkout_session",
        json!({ "meta": meta(), "id": id }),
    )
    .await;
    assert_acp_valid("CheckoutSession", &fetched);
    assert_eq!(fetched["id"], created["id"]);

    let updated = tool(
        &server,
        "update_checkout_session",
        json!({ "meta": meta(), "id": id, "payload": { "line_items": [{ "id": "SKU-2" }] } }),
    )
    .await;
    assert_acp_valid("CheckoutSession", &updated);
    let items: Vec<&str> = updated["line_items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["item"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(items, ["SKU-2"], "line_items replace the session's items");

    let completed = tool(
        &server,
        "complete_checkout_session",
        json!({ "meta": meta_with_key("idem-1"), "id": id, "payload": complete_payload() }),
    )
    .await;
    assert_acp_valid("CheckoutSessionWithOrder", &completed);
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["order"]["checkout_session_id"], id.as_str());
    assert!(completed["order"]["permalink_url"]
        .as_str()
        .unwrap()
        .starts_with("https://orchestrator.example.com/"));
}

#[tokio::test]
async fn a_session_created_over_mcp_is_readable_over_rest() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let rest = server
        .get(&format!("/api/v1/acp/checkout_sessions/{id}"))
        .add_header(
            HeaderName::from_static("api-version"),
            HeaderValue::from_static(API_VERSION),
        )
        .await;
    rest.assert_status_ok();
    let body: Value = rest.json();
    assert_eq!(body["id"], id);
}

#[tokio::test]
async fn cancel_takes_an_optional_payload_and_refuses_a_second_cancel() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let canceled = tool(
        &server,
        "cancel_checkout_session",
        json!({
            "meta": meta(),
            "id": id,
            "payload": { "intent_trace": { "reason_code": "price_sensitivity" } }
        }),
    )
    .await;
    assert_acp_valid("CheckoutSession", &canceled);
    assert_eq!(canceled["status"], "canceled");
    // ACP: a canceled session is not cancelable (REST answers 405).
    let again = tool_error(
        &server,
        "cancel_checkout_session",
        json!({ "meta": meta(), "id": id }),
    )
    .await;
    assert_acp_error(&again, "invalid_request", "session_not_cancelable");
}

// --- idempotency ------------------------------------------------------------

#[tokio::test]
async fn completing_again_with_the_same_key_replays_the_order() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let args =
        json!({ "meta": meta_with_key("idem-replay"), "id": id, "payload": complete_payload() });
    let first = tool(&server, "complete_checkout_session", args.clone()).await;
    let second = tool(&server, "complete_checkout_session", args).await;
    assert_eq!(first["order"]["id"], second["order"]["id"]);
}

#[tokio::test]
async fn completing_without_a_key_is_still_idempotent_per_session() {
    let server = server();
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let args = json!({ "meta": meta(), "id": id, "payload": complete_payload() });
    let first = tool(&server, "complete_checkout_session", args.clone()).await;
    let second = tool(&server, "complete_checkout_session", args).await;
    assert_eq!(first["order"]["id"], second["order"]["id"]);
}

#[tokio::test]
async fn a_key_spent_on_another_session_is_an_idempotency_conflict() {
    let server = server();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let created = tool(
            &server,
            "create_checkout_session",
            json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
        )
        .await;
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    tool(
        &server,
        "complete_checkout_session",
        json!({ "meta": meta_with_key("idem-shared"), "id": ids[0], "payload": complete_payload() }),
    )
    .await;
    let error = tool_error(
        &server,
        "complete_checkout_session",
        json!({ "meta": meta_with_key("idem-shared"), "id": ids[1], "payload": complete_payload() }),
    )
    .await;
    assert_acp_error(&error, "invalid_request", "idempotency_conflict");
}

// --- errors -----------------------------------------------------------------

#[tokio::test]
async fn an_unknown_session_is_session_not_found() {
    let error = tool_error(
        &server(),
        "get_checkout_session",
        json!({ "meta": meta(), "id": "cs_00000000-0000-0000-0000-000000000000" }),
    )
    .await;
    assert_acp_error(&error, "invalid_request", "session_not_found");
    assert_eq!(error["data"]["param"], "$.id");
}

#[tokio::test]
async fn a_payload_that_breaks_the_acp_schema_is_an_invalid_request() {
    let error = tool_error(
        &server(),
        "create_checkout_session",
        json!({ "meta": meta(), "payload": { "line_items": [{ "id": "SKU-1" }], "capabilities": {} } }),
    )
    .await;
    assert_acp_error(&error, "invalid_request", "invalid_payload");
    assert!(
        error["data"]["param"]
            .as_str()
            .unwrap()
            .starts_with("$.payload"),
        "{error:#}"
    );
}

#[tokio::test]
async fn an_unsupported_api_version_lists_the_supported_ones() {
    let error = tool_error(
        &server(),
        "create_checkout_session",
        json!({ "meta": { "api_version": "2020-01-01" }, "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    assert_acp_error(&error, "invalid_request", "unsupported_api_version");
    assert_eq!(error["data"]["supported_versions"], json!([API_VERSION]));
}

#[tokio::test]
async fn malformed_tool_calls_are_invalid_params() {
    let server = server();
    // No meta: the JSON-RPC envelope itself is malformed.
    let missing_meta = tool_error(
        &server,
        "create_checkout_session",
        json!({ "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    assert_eq!(missing_meta["code"], -32602);
    let missing_id = tool_error(&server, "get_checkout_session", json!({ "meta": meta() })).await;
    assert_eq!(missing_id["code"], -32602);
    let unknown = tool_error(&server, "delegate_payment", json!({ "meta": meta() })).await;
    assert_eq!(unknown["code"], -32602);
}

#[tokio::test]
async fn without_a_merchant_the_session_is_refused() {
    let server = TestServer::new(app::app().with_state(base_state()));
    let error = tool_error(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    assert_acp_error(&error, "invalid_request", "merchant_required");

    // A meta.merchant_id (meta is open for extensions) names one.
    let mut with_merchant = meta();
    with_merchant["merchant_id"] = json!("m-2");
    let created = tool(
        &server,
        "create_checkout_session",
        json!({ "meta": with_merchant, "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    assert_acp_valid("CheckoutSession", &created);
}

#[tokio::test]
async fn another_tenants_session_is_forbidden() {
    let server = two_tenant_server();
    let created = tool_as(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
        Some("token-a"),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    for (name, arguments) in [
        ("get_checkout_session", json!({ "meta": meta(), "id": id })),
        (
            "update_checkout_session",
            json!({ "meta": meta(), "id": id, "payload": { "line_items": [{ "id": "SKU-2" }] } }),
        ),
        (
            "complete_checkout_session",
            json!({ "meta": meta_with_key("idem-t"), "id": id, "payload": complete_payload() }),
        ),
        (
            "cancel_checkout_session",
            json!({ "meta": meta(), "id": id }),
        ),
    ] {
        let error = tool_error_as(&server, name, arguments, Some("token-b")).await;
        assert_acp_error(&error, "invalid_request", "forbidden");
    }
    // The owner still sees an untouched session.
    let mine = tool_as(
        &server,
        "get_checkout_session",
        json!({ "meta": meta(), "id": id }),
        Some("token-a"),
    )
    .await;
    assert_eq!(mine["status"], "ready_for_payment");
}

#[tokio::test]
async fn a_caller_without_credentials_is_refused_at_the_mcp_server() {
    let response = post(&two_tenant_server(), rpc("tools/list", json!({})), None).await;
    response.assert_status(StatusCode::UNAUTHORIZED);
}

// --- discovery and metrics --------------------------------------------------

#[tokio::test]
async fn acp_discovery_lists_the_mcp_transport() {
    let server = server();
    let document: Value = server.get("/.well-known/acp.json").await.json();
    assert_acp_valid("DiscoveryResponse", &document);
    assert_eq!(document["transports"], json!(["rest", "mcp"]));
    // The advertised transport is served.
    post(&server, rpc("tools/list", json!({})), None)
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn tool_calls_are_counted_timed_and_errors_labelled_by_code() {
    let server = server();
    tool(
        &server,
        "create_checkout_session",
        json!({ "meta": meta(), "payload": create_payload(&["SKU-1"]) }),
    )
    .await;
    tool_error(
        &server,
        "get_checkout_session",
        json!({ "meta": meta(), "id": "cs_00000000-0000-0000-0000-000000000000" }),
    )
    .await;
    let metrics = server.get("/metrics").await.text();
    for line in [
        r#"orchestrator_operation_calls_total{operation="acp_mcp_create_checkout_session",status="success"}"#,
        r#"orchestrator_operation_calls_total{operation="acp_mcp_get_checkout_session",status="session_not_found"}"#,
        r#"orchestrator_operation_latency_seconds_count{operation="acp_mcp_create_checkout_session",status="success"}"#,
    ] {
        assert!(metrics.contains(line), "missing {line}\n{metrics}");
    }
}
