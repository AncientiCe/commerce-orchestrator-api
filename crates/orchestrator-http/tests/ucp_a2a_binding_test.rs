//! UCP's A2A binding for checkout (UCP `2026-08-25`,
//! `specification/shopping/checkout/a2a`): the `a2a` transport of
//! `dev.ucp.shopping` in `/.well-known/ucp`, the UCP extension on the Agent
//! Card, and checkout actions carried in DataParts with `a2a.ucp.*` keys.
//!
//! Envelopes are validated against the vendored official
//! `transports/a2a_message.json`, and every checkout against
//! `shopping/checkout.json`.

mod common;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestRequest, TestResponse, TestServer};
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
use std::sync::Arc;

const BASE: &str = "https://orchestrator.example.com";
const JSONRPC: &str = "/api/v1/a2a/jsonrpc";
const PROFILE: &str = "https://platform.example/profiles/shopping-agent.json";
const UCP_EXTENSION: &str = "https://ucp.dev/2026-08-25/specification/reference";

fn facade() -> orchestrator_api::OrchestratorFacade {
    let catalog = MockCatalogProvider::default();
    for (id, price) in [("SKU-1", 1000), ("SKU-2", 2500)] {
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

/// A deployment with the merchant and currency that UCP's `add_to_checkout`
/// action does not carry.
fn state() -> AppState {
    AppState::new(facade())
        .with_discovery_base_url(BASE.to_string())
        .with_default_merchant_id("m1".to_string())
        .with_catalog_currency("USD".to_string())
}

fn server() -> TestServer {
    TestServer::new(app::app().with_state(state()))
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
            state()
                .production_mode(true)
                .with_authn(Arc::new(TwoTenants)),
        ),
    )
}

fn data_part(data: Value) -> Value {
    json!({ "kind": "data", "data": data })
}

fn add_to_checkout(product: &str, quantity: u32) -> Vec<Value> {
    vec![data_part(
        json!({ "action": "add_to_checkout", "product_id": product, "quantity": quantity }),
    )]
}

fn action(name: &str) -> Vec<Value> {
    vec![data_part(json!({ "action": name }))]
}

fn complete_parts() -> Vec<Value> {
    vec![
        data_part(json!({ "action": "complete_checkout" })),
        data_part(json!({
            "a2a.ucp.checkout.payment": {
                "id": "instr_1",
                "handler_id": "card",
                "type": "card",
                "credential": { "type": "token", "token": "tok_visa" }
            },
            "a2a.ucp.checkout.signals": {
                "dev.ucp.buyer_ip": "203.0.113.42",
                "dev.ucp.user_agent": "Mozilla/5.0"
            }
        })),
    ]
}

/// A UCP `message/send` request, shaped like the examples in the binding.
fn message_send(context_id: Option<&str>, message_id: &str, parts: Vec<Value>) -> Value {
    let mut message = json!({
        "role": "user",
        "parts": parts,
        "messageId": message_id,
        "kind": "message",
    });
    if let Some(context_id) = context_id {
        message["contextId"] = json!(context_id);
    }
    json!({ "jsonrpc": "2.0", "id": 1, "method": "message/send", "params": { "message": message } })
}

fn ucp_request(server: &TestServer, body: &Value, token: Option<&str>) -> TestRequest {
    let mut request = server
        .post(JSONRPC)
        .add_header("ucp-agent", format!("profile=\"{PROFILE}\""))
        .add_header("x-a2a-extensions", UCP_EXTENSION)
        .json(body);
    if let Some(token) = token {
        request = request.add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
    }
    request
}

async fn send_as(
    server: &TestServer,
    context_id: Option<&str>,
    message_id: &str,
    parts: Vec<Value>,
    token: Option<&str>,
) -> TestResponse {
    ucp_request(server, &message_send(context_id, message_id, parts), token).await
}

/// The `a2a.ucp.checkout` payload of a successful reply and the reply's
/// contextId, after validating the envelope against UCP's A2A schema.
fn checkout_of(response: &TestResponse) -> (String, Value) {
    let body: Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert!(body.get("error").is_none(), "{body:#}");
    assert_valid("transports/a2a_message.json#/$defs/message_response", &body);
    let message = &body["result"];
    assert_eq!(message["role"], "agent");
    let checkout = message["parts"][0]["data"]["a2a.ucp.checkout"].clone();
    assert!(checkout.is_object(), "a2a.ucp.checkout DataPart: {body:#}");
    (message["contextId"].as_str().unwrap().to_string(), checkout)
}

async fn send(
    server: &TestServer,
    context_id: Option<&str>,
    message_id: &str,
    parts: Vec<Value>,
) -> (String, Value) {
    let response = send_as(server, context_id, message_id, parts, None).await;
    response.assert_status_ok();
    checkout_of(&response)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn total_quantity(checkout: &Value) -> u64 {
    checkout["line_items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["quantity"].as_u64().unwrap())
        .sum()
}

fn rpc_error(response: &TestResponse) -> Value {
    let body: Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert!(body["error"].is_object(), "expected an error: {body:#}");
    body["error"].clone()
}

#[tokio::test]
async fn discovery_lists_the_a2a_transport_pointing_at_the_agent_card() {
    let profile: Value = server().get("/.well-known/ucp").await.json();
    let a2a = profile["ucp"]["services"]["dev.ucp.shopping"]
        .as_array()
        .unwrap()
        .iter()
        .find(|binding| binding["transport"] == "a2a")
        .expect("an a2a binding under dev.ucp.shopping")
        .clone();
    assert_eq!(a2a["version"], UCP_LATEST_VERSION);
    assert_eq!(
        a2a["spec"],
        format!("https://ucp.dev/{UCP_LATEST_VERSION}/specification/overview")
    );
    assert_eq!(
        a2a["endpoint"],
        format!("{BASE}/.well-known/agent-card.json")
    );
    assert!(a2a.get("schema").is_none(), "A2A has no schema document");
    assert_valid("profile.json#/$defs/business_schema", &profile);
}

#[tokio::test]
async fn the_agent_card_advertises_the_ucp_extension_and_checkout_skill() {
    let card: Value = server().get("/.well-known/agent-card.json").await.json();
    assert_valid(
        "transports/a2a_message.json#/$defs/agent_card",
        &card["capabilities"],
    );
    let extension = card["capabilities"]["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ext| ext["uri"] == UCP_EXTENSION)
        .expect("the UCP extension");
    assert_eq!(
        extension["params"]["capabilities"]["dev.ucp.shopping.checkout"],
        json!([{ "version": UCP_LATEST_VERSION }])
    );
    assert!(card["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|skill| skill["id"] == "ucp-checkout"));
}

#[tokio::test]
async fn a_checkout_built_over_a2a_completes_and_reads_back_over_rest_and_mcp() {
    let server = server();
    let (context_id, created) = send(&server, None, &new_id(), add_to_checkout("SKU-1", 1)).await;
    assert_valid("shopping/checkout.json", &created);
    assert_eq!(created["ucp"]["version"], UCP_LATEST_VERSION);
    let checkout_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(context_id, checkout_id, "the context carries the checkout");

    let (same_context, grown) = send(
        &server,
        Some(&context_id),
        &new_id(),
        add_to_checkout("SKU-2", 2),
    )
    .await;
    assert_eq!(same_context, context_id);
    assert_valid("shopping/checkout.json", &grown);
    assert_eq!(grown["id"], checkout_id);
    assert_eq!(total_quantity(&grown), 3);

    let (_, fetched) = send(
        &server,
        Some(&context_id),
        &new_id(),
        action("get_checkout"),
    )
    .await;
    assert_eq!(fetched["id"], checkout_id);

    let (_, completed) = send(&server, Some(&context_id), &new_id(), complete_parts()).await;
    assert_valid("shopping/checkout.json", &completed);
    assert_eq!(completed["status"], "completed");
    let order_id = completed["order"]["id"]
        .as_str()
        .expect("order.id")
        .to_string();
    assert!(completed["order"]["permalink_url"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://")));

    let rest: Value = server
        .get(&format!("/api/v1/ucp/checkout-sessions/{checkout_id}"))
        .await
        .json();
    assert_eq!(rest["id"], checkout_id);
    assert_eq!(total_quantity(&rest), 3);

    let mcp: Value = server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "get_checkout", "arguments": {
                "meta": { "ucp-agent": { "profile": PROFILE } }, "id": checkout_id
            } }
        }))
        .await
        .json();
    assert_eq!(mcp["result"]["structuredContent"]["id"], checkout_id);

    let order: Value = server
        .get(&format!("/api/v1/ucp/orders/{order_id}"))
        .await
        .json();
    assert_eq!(order["checkout_id"], checkout_id);
}

#[tokio::test]
async fn a_checkout_created_over_rest_is_driven_over_a2a() {
    let server = server();
    let created: Value = server
        .post("/api/v1/ucp/checkout-sessions")
        .json(&json!({
            "currency": "USD",
            "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }],
        }))
        .await
        .json();
    let id = created["id"].as_str().unwrap();
    let (context_id, fetched) = send(&server, Some(id), &new_id(), action("get_checkout")).await;
    assert_eq!(context_id, id);
    assert_eq!(fetched["id"], id);
    let (_, completed) = send(&server, Some(id), &new_id(), complete_parts()).await;
    assert_eq!(completed["status"], "completed");
}

#[tokio::test]
async fn create_update_and_cancel_take_a_ucp_checkout_body() {
    let server = server();
    let (context_id, created) = send(
        &server,
        None,
        &new_id(),
        vec![data_part(json!({
            "action": "create_checkout",
            "a2a.ucp.checkout": {
                "currency": "USD",
                "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }],
            },
        }))],
    )
    .await;
    assert_valid("shopping/checkout.json", &created);
    let line_id = created["line_items"][0]["id"].as_str().unwrap().to_string();

    let (_, updated) = send(
        &server,
        Some(&context_id),
        &new_id(),
        vec![data_part(json!({
            "action": "update_checkout",
            "a2a.ucp.checkout": {
                "currency": "USD",
                "line_items": [{ "id": line_id, "item": { "id": "SKU-1" }, "quantity": 4 }],
            },
        }))],
    )
    .await;
    assert_valid("shopping/checkout.json", &updated);
    assert_eq!(total_quantity(&updated), 4);

    let (_, cancelled) = send(
        &server,
        Some(&context_id),
        &new_id(),
        action("cancel_checkout"),
    )
    .await;
    assert_valid("shopping/checkout.json", &cancelled);
    assert_eq!(cancelled["status"], "canceled");
    // Cancelling again is not an error.
    let (_, again) = send(
        &server,
        Some(&context_id),
        &new_id(),
        action("cancel_checkout"),
    )
    .await;
    assert_eq!(again["status"], "canceled");
}

#[tokio::test]
async fn the_http_json_binding_carries_ucp_checkouts_too() {
    let response = server()
        .post("/api/v1/a2a/message:send")
        .add_header("a2a-version", "1.0")
        .add_header("ucp-agent", format!("profile=\"{PROFILE}\""))
        .add_header("a2a-extensions", UCP_EXTENSION)
        .json(&json!({
            "message": {
                "messageId": new_id(),
                "role": "ROLE_USER",
                "parts": [{ "data": { "action": "add_to_checkout", "product_id": "SKU-1", "quantity": 1 } }],
            }
        }))
        .await;
    response.assert_status_ok();
    assert!(response
        .headers()
        .get_all("a2a-extensions")
        .iter()
        .any(|value| value.to_str().unwrap().contains(UCP_EXTENSION)));
    let body: Value = serde_json::from_slice(response.as_bytes()).unwrap();
    let checkout = &body["message"]["parts"][0]["data"]["a2a.ucp.checkout"];
    assert_valid("shopping/checkout.json", checkout);
    assert_eq!(body["message"]["contextId"], checkout["id"]);
}

#[tokio::test]
async fn the_activated_extension_is_echoed() {
    let response = send_as(
        &server(),
        None,
        &new_id(),
        add_to_checkout("SKU-1", 1),
        None,
    )
    .await;
    response.assert_status_ok();
    let echoed = response.headers()["x-a2a-extensions"].to_str().unwrap();
    assert!(echoed.contains(UCP_EXTENSION), "{echoed}");
}

#[tokio::test]
async fn a_retried_message_is_applied_once() {
    let server = server();
    let message_id = new_id();
    let (context_id, first) = send(&server, None, &message_id, add_to_checkout("SKU-1", 1)).await;
    let (retry_context, retried) =
        send(&server, None, &message_id, add_to_checkout("SKU-1", 1)).await;
    assert_eq!(retry_context, context_id);
    assert_eq!(retried["id"], first["id"]);
    assert_eq!(total_quantity(&retried), 1);

    let complete_id = new_id();
    let (_, completed) = send(&server, Some(&context_id), &complete_id, complete_parts()).await;
    let (_, replayed) = send(&server, Some(&context_id), &complete_id, complete_parts()).await;
    assert_eq!(replayed["order"]["id"], completed["order"]["id"]);

    // The same messageId with a different message is a conflict, not a replay.
    let response = send_as(
        &server,
        None,
        &message_id,
        add_to_checkout("SKU-2", 5),
        None,
    )
    .await;
    response.assert_status(StatusCode::CONFLICT);
    let error = rpc_error(&response);
    assert_eq!(error["code"], -32000);
    assert_eq!(error["data"]["reason"], "IDEMPOTENCY_CONFLICT");
}

#[tokio::test]
async fn another_tenants_checkout_is_refused() {
    let server = two_tenant_server();
    let response = send_as(
        &server,
        None,
        &new_id(),
        add_to_checkout("SKU-1", 1),
        Some("token-a"),
    )
    .await;
    response.assert_status_ok();
    let (context_id, _) = checkout_of(&response);

    for parts in [
        action("get_checkout"),
        add_to_checkout("SKU-1", 1),
        action("cancel_checkout"),
        complete_parts(),
    ] {
        let response = send_as(
            &server,
            Some(&context_id),
            &new_id(),
            parts.clone(),
            Some("token-b"),
        )
        .await;
        response.assert_status(StatusCode::FORBIDDEN);
        let error = rpc_error(&response);
        assert_eq!(error["code"], -32000, "{parts:?}");
        assert_eq!(error["data"]["reason"], "TENANT_MISMATCH", "{parts:?}");
    }

    // The owner's checkout is untouched.
    let response = send_as(
        &server,
        Some(&context_id),
        &new_id(),
        action("get_checkout"),
        Some("token-a"),
    )
    .await;
    let (_, checkout) = checkout_of(&response);
    assert_eq!(total_quantity(&checkout), 1);
    assert_ne!(checkout["status"], "canceled");
}

#[tokio::test]
async fn a_missing_platform_profile_is_a_discovery_error() {
    let response = server()
        .post(JSONRPC)
        .json(&message_send(None, &new_id(), add_to_checkout("SKU-1", 1)))
        .await;
    let error = rpc_error(&response);
    assert_eq!(error["code"], -32001);
    assert_eq!(error["data"]["code"], "invalid_profile_url");
}

#[tokio::test]
async fn an_unknown_checkout_is_a_ucp_error_response() {
    let response = send_as(
        &server(),
        Some(&new_id()),
        &new_id(),
        action("get_checkout"),
        None,
    )
    .await;
    response.assert_status_ok();
    let (_, payload) = checkout_of(&response);
    assert_valid("common/types/error_response.json", &payload);
    assert_eq!(payload["messages"][0]["code"], "not_found");
}

#[tokio::test]
async fn messages_the_binding_does_not_define_are_invalid_params() {
    let server = server();
    for parts in [
        action("teleport_checkout"),
        vec![data_part(json!({ "a2a.ucp.checkout.payment": {} }))],
        vec![
            data_part(json!({ "action": "complete_checkout" })),
            data_part(json!({ "ap2": { "checkout_mandate": "eyJhbGciOiJFUzI1NiJ9.e30.sig" } })),
        ],
    ] {
        let response = send_as(&server, None, &new_id(), parts.clone(), None).await;
        assert_eq!(rpc_error(&response)["code"], -32602, "{parts:?}");
    }
}

#[tokio::test]
async fn ucp_actions_are_counted_timed_and_errors_labelled_by_kind() {
    let server = server();
    send(&server, None, &new_id(), add_to_checkout("SKU-1", 1)).await;
    send_as(
        &server,
        Some(&new_id()),
        &new_id(),
        action("get_checkout"),
        None,
    )
    .await;
    let metrics = server.get("/metrics").await.text();
    assert!(
        metrics.contains(
            r#"orchestrator_operation_calls_total{operation="a2a_ucp_add_to_checkout",status="success"}"#
        ),
        "{metrics}"
    );
    assert!(metrics.contains(
        r#"orchestrator_operation_calls_total{operation="a2a_ucp_get_checkout",status="not_found"}"#
    ));
    assert!(metrics.contains(
        r#"orchestrator_operation_latency_seconds_count{operation="a2a_ucp_add_to_checkout",status="success"}"#
    ));
}

fn complete_parts_with(token: &str) -> Vec<Value> {
    vec![
        data_part(json!({ "action": "complete_checkout" })),
        data_part(json!({
            "a2a.ucp.checkout.payment": {
                "id": "instr_3ds",
                "handler_id": "card",
                "type": "card",
                "credential": { "type": "token", "token": token }
            }
        })),
    ]
}

#[tokio::test]
async fn a_3ds_step_up_is_a_payment_authentication_action_over_a2a() {
    let server = server();
    let (context_id, _) = send(&server, None, &new_id(), add_to_checkout("SKU-1", 1)).await;
    let (_, paused) = send(
        &server,
        Some(&context_id),
        &new_id(),
        complete_parts_with("tok_3ds_challenge"),
    )
    .await;
    assert_valid(
        "common/payment_authentication.json#/$defs/dev.ucp.shopping.checkout",
        &paused,
    );
    assert_eq!(paused["status"], "complete_in_progress");
    let action = &paused["actions"]["dev.ucp.common.payment.three_ds_challenge"][0];
    assert_eq!(action["config"]["payment_instrument_id"], "instr_3ds");

    // After action.done the platform reads the checkout again.
    let (_, finished) = send(
        &server,
        Some(&context_id),
        &new_id(),
        action_parts("get_checkout"),
    )
    .await;
    assert_eq!(finished["status"], "completed");
    assert!(finished["order"]["id"].is_string());
    assert!(finished.get("actions").is_none());
}

fn action_parts(name: &str) -> Vec<Value> {
    action(name)
}

/// Two replicas behind one load balancer share their stores (here, one
/// facade), so a retry that lands on the other replica is still a replay.
#[tokio::test]
async fn a_retry_on_another_replica_is_replayed() {
    let shared = facade();
    let replica = || {
        TestServer::new(
            app::app().with_state(
                AppState::new(shared.clone())
                    .with_discovery_base_url(BASE.to_string())
                    .with_default_merchant_id("m1".to_string())
                    .with_catalog_currency("USD".to_string()),
            ),
        )
    };
    let (first_replica, second_replica) = (replica(), replica());
    let message_id = new_id();
    let (context_id, first) = send(
        &first_replica,
        None,
        &message_id,
        add_to_checkout("SKU-1", 1),
    )
    .await;
    let (retry_context, retried) = send(
        &second_replica,
        None,
        &message_id,
        add_to_checkout("SKU-1", 1),
    )
    .await;
    assert_eq!(
        retry_context, context_id,
        "the same checkout, not a new one"
    );
    assert_eq!(retried["id"], first["id"]);
    assert_eq!(total_quantity(&retried), 1);

    let conflict = send_as(
        &second_replica,
        None,
        &message_id,
        add_to_checkout("SKU-2", 3),
        None,
    )
    .await;
    conflict.assert_status(StatusCode::CONFLICT);
    assert_eq!(
        rpc_error(&conflict)["data"]["reason"],
        "IDEMPOTENCY_CONFLICT"
    );
}

#[tokio::test]
async fn a_failed_message_does_not_spend_its_message_id() {
    let server = server();
    let message_id = new_id();
    let (_, refused) = send(
        &server,
        None,
        &message_id,
        add_to_checkout("NO-SUCH-SKU", 1),
    )
    .await;
    assert_eq!(refused["messages"][0]["code"], "not_found");
    let (_, applied) = send(&server, None, &message_id, add_to_checkout("SKU-1", 2)).await;
    assert_eq!(total_quantity(&applied), 2);
}
