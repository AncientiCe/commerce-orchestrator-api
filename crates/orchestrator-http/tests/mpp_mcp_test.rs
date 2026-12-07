//! MPP over MCP on the native MCP server (`POST /api/v1/mcp/message`).
//!
//! The MPP MCP transport carries the same challenge, credential and receipt
//! as the HTTP `Payment` scheme, as JSON: a payment-required tool call is the
//! JSON-RPC error `-32042` with `data.challenges`, the credential comes back in
//! `params._meta["org.paymentauth/credential"]`, and the receipt is
//! `result._meta["org.paymentauth/receipt"]`. A proof the payment provider
//! refuses is `-32043`.

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue};
use axum_test::{TestResponse, TestServer};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use orchestrator_api::mpp::{encode_json, MppChallenge};
use orchestrator_core::contract::{CheckoutRequest, PaymentLifecycleRequest};
use orchestrator_http::{app, AppState, MppSettings};
use provider_contracts::{AuthResult, PaymentError, PaymentOperationResult, PaymentProvider};
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPricingProvider, MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const SECRET: &[u8] = b"test-mpp-challenge-secret";
const REALM: &str = "shop.example";
const ENDPOINT: &str = "/api/v1/mcp/message";
const CREDENTIAL_KEY: &str = "org.paymentauth/credential";
const RECEIPT_KEY: &str = "org.paymentauth/receipt";

/// Authorizes only credentials whose method payload carries `"proof": "ok"`,
/// and remembers what it was handed.
#[derive(Default)]
struct ProofCheckingProvider {
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl PaymentProvider for ProofCheckingProvider {
    async fn authorize(&self, request: &CheckoutRequest) -> Result<AuthResult, PaymentError> {
        let token = request.payment_intent.token_or_reference.clone();
        self.seen.lock().unwrap().push(token.clone());
        let credential: Value = URL_SAFE_NO_PAD
            .decode(&token)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        Ok(AuthResult {
            authorized: credential["payload"]["proof"] == "ok",
            reference: format!("pay_{}", request.idempotency_key),
        })
    }
    async fn capture(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        Ok(PaymentOperationResult {
            success: true,
            reference: request.transaction_id.clone(),
        })
    }
    async fn void(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        self.capture(request).await
    }
    async fn refund(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        self.capture(request).await
    }
}

fn server_with(mpp: Option<MppSettings>) -> (TestServer, Arc<ProofCheckingProvider>) {
    let catalog = MockCatalogProvider::default();
    catalog.add_item(provider_contracts::CatalogItem {
        id: "SKU-1".to_string(),
        title: "Test Product".to_string(),
        price_minor: 1000,
        categories: Vec::new(),
    });
    let payments = Arc::new(ProofCheckingProvider::default());
    let facade = orchestrator_api::OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        payments.clone(),
        Arc::new(MockReceiptProvider),
        orchestrator_core::policy::PolicyEngine::default(),
    );
    let mut state = AppState::new(facade);
    if let Some(settings) = mpp {
        state = state.with_mpp(settings);
    }
    (TestServer::new(app::app().with_state(state)), payments)
}

fn settings() -> MppSettings {
    MppSettings::new(SECRET.to_vec(), REALM.to_string(), 300).expect("valid settings")
}

/// A cart ready for checkout, returned as the `execute_checkout` arguments.
async fn ready_checkout(server: &TestServer, key: &str, method_type: Option<&str>) -> Value {
    let cart: Value = server
        .post("/api/v1/cart/commands")
        .json(&json!({ "command": { "kind": "create_cart", "merchant_id": "m1", "currency": "USD" } }))
        .await
        .json();
    let cart_id = cart["cart_id"].as_str().unwrap().to_string();
    let cart: Value = server
        .post("/api/v1/cart/commands")
        .json(&json!({ "command": { "kind": "add_item", "item_id": "SKU-1", "quantity": 1 }, "cart_id": cart_id }))
        .await
        .json();
    let version = cart["version"].as_u64().unwrap();
    let cart: Value = server
        .post("/api/v1/cart/commands")
        .json(&json!({ "command": { "kind": "start_checkout", "cart_id": cart_id, "cart_version": version } }))
        .await
        .json();
    let mut payment_intent = json!({
        "amount_minor": cart["total_minor"],
        "token_or_reference": "pending",
    });
    if let Some(kind) = method_type {
        payment_intent["payment_method_type"] = json!(kind);
        payment_intent["mpp_method"] = json!("tempo");
        payment_intent["mpp_intent"] = json!("charge");
    }
    json!({
        "tenant_id": "dev",
        "merchant_id": "m1",
        "cart_id": cart_id,
        "cart_version": cart["version"],
        "currency": "USD",
        "payment_intent": payment_intent,
        "idempotency_key": key,
    })
}

fn call_body(arguments: &Value, credential: Option<Value>) -> Value {
    let mut params = json!({ "name": "execute_checkout", "arguments": arguments });
    if let Some(credential) = credential {
        params["_meta"] = json!({ CREDENTIAL_KEY: credential });
    }
    json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": params })
}

async fn call(server: &TestServer, arguments: &Value, credential: Option<Value>) -> Value {
    let response = server
        .post(ENDPOINT)
        .json(&call_body(arguments, credential))
        .await;
    response.assert_status_ok();
    response.json()
}

/// The first challenge of a `-32042` / `-32043` error.
fn challenge_of(body: &Value) -> MppChallenge {
    serde_json::from_value(body["error"]["data"]["challenges"][0].clone())
        .unwrap_or_else(|e| panic!("no challenge in {body:#}: {e}"))
}

fn problem_of(body: &Value) -> String {
    body["error"]["data"]["problem"]["type"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn credential(challenge: &MppChallenge, proof: &str) -> Value {
    json!({ "challenge": challenge, "payload": { "proof": proof } })
}

async fn challenge_for(server: &TestServer, arguments: &Value) -> MppChallenge {
    challenge_of(&call(server, arguments, None).await)
}

#[tokio::test]
async fn an_mpp_tool_call_without_a_credential_is_payment_required() {
    let (server, payments) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-challenge", Some("mpp")).await;

    let body = call(&server, &arguments, None).await;

    assert_eq!(body["id"], 9);
    assert!(body.get("result").is_none());
    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(body["error"]["message"], "Payment Required");
    assert_eq!(body["error"]["data"]["httpStatus"], 402);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/payment-required"
    );
    assert_eq!(body["error"]["data"]["problem"]["status"], 402);
    let challenge = challenge_of(&body);
    assert_eq!(challenge.realm, REALM);
    assert_eq!(challenge.method, "tempo");
    assert_eq!(challenge.intent, "charge");
    assert!(
        challenge.header.is_none(),
        "over MCP the credential goes in _meta, not a header"
    );
    assert!(challenge.expires.is_some() && challenge.digest.is_some());
    challenge
        .verify_binding(SECRET)
        .expect("bound with the server secret");
    let request: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&challenge.request).unwrap()).unwrap();
    assert_eq!(
        request,
        json!({ "amount": arguments["payment_intent"]["amount_minor"].to_string(), "currency": "usd" })
    );
    assert!(
        payments.seen.lock().unwrap().is_empty(),
        "nothing was charged"
    );
}

#[tokio::test]
async fn a_valid_credential_completes_checkout_with_a_receipt_in_meta() {
    let (server, payments) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-paid", Some("mpp")).await;
    let challenge = challenge_for(&server, &arguments).await;
    let paid = credential(&challenge, "ok");

    let body = call(&server, &arguments, Some(paid.clone())).await;

    assert!(body.get("error").is_none(), "{body:#}");
    assert_eq!(body["result"]["status"], "Completed");
    let receipt = &body["result"]["_meta"][RECEIPT_KEY];
    assert_eq!(receipt["status"], "success");
    assert_eq!(receipt["method"], "tempo");
    assert_eq!(receipt["challengeId"], challenge.id.as_str());
    assert_eq!(receipt["reference"], "pay_mcp-paid");
    assert!(receipt["timestamp"]
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .is_ok());
    let seen = payments.seen.lock().unwrap();
    let forwarded = seen.last().expect("the provider saw the credential");
    let forwarded: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(forwarded).unwrap()).unwrap();
    assert_eq!(
        forwarded, paid,
        "the provider gets the credential base64url-encoded, as over HTTP"
    );
}

#[tokio::test]
async fn a_credential_is_accepted_only_once() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-replay", Some("mpp")).await;
    let challenge = challenge_for(&server, &arguments).await;
    let paid = credential(&challenge, "ok");
    let first = call(&server, &arguments, Some(paid.clone())).await;
    assert!(first.get("error").is_none(), "{first:#}");

    let replay = call(&server, &arguments, Some(paid)).await;

    assert_eq!(replay["error"]["code"], -32042);
    assert_eq!(
        problem_of(&replay),
        "https://paymentauth.org/problems/invalid-challenge"
    );
    assert_ne!(challenge_of(&replay).id, challenge.id, "a fresh challenge");
    assert!(replay.get("result").is_none());
}

#[tokio::test]
async fn a_credential_cannot_pay_for_different_arguments() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-original", Some("mpp")).await;
    let challenge = challenge_for(&server, &arguments).await;
    let mut other = arguments.clone();
    other["idempotency_key"] = json!("mcp-other");

    let body = call(&server, &other, Some(credential(&challenge, "ok"))).await;

    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/invalid-challenge"
    );
}

#[tokio::test]
async fn a_wrong_amount_is_refused() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-amount", Some("mpp")).await;
    let mut challenge = challenge_for(&server, &arguments).await;
    challenge.request = encode_json(&json!({ "amount": "1", "currency": "usd" })).unwrap();

    let body = call(&server, &arguments, Some(credential(&challenge, "ok"))).await;

    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/invalid-challenge"
    );
}

#[tokio::test]
async fn a_wrong_realm_is_refused() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-realm", Some("mpp")).await;
    let mut challenge = challenge_for(&server, &arguments).await;
    challenge.realm = "elsewhere.example".to_string();
    challenge.bind(SECRET).unwrap();

    let body = call(&server, &arguments, Some(credential(&challenge, "ok"))).await;

    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/invalid-challenge"
    );
}

#[tokio::test]
async fn an_expired_challenge_is_refused() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-expired", Some("mpp")).await;
    let mut challenge = challenge_for(&server, &arguments).await;
    challenge.expires = Some("2020-01-01T00:00:00Z".to_string());
    challenge.bind(SECRET).unwrap();

    let body = call(&server, &arguments, Some(credential(&challenge, "ok"))).await;

    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/payment-expired"
    );
}

#[tokio::test]
async fn a_malformed_credential_is_refused_with_a_fresh_challenge() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-malformed", Some("mpp")).await;

    let body = call(&server, &arguments, Some(json!("Payment not-an-object"))).await;

    assert_eq!(body["error"]["code"], -32042);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/malformed-credential"
    );
    challenge_of(&body);
}

#[tokio::test]
async fn a_declined_proof_is_verification_failed_with_a_fresh_challenge() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-declined", Some("mpp")).await;
    let challenge = challenge_for(&server, &arguments).await;

    let body = call(&server, &arguments, Some(credential(&challenge, "bad"))).await;

    assert_eq!(body["error"]["code"], -32043);
    assert_eq!(
        problem_of(&body),
        "https://paymentauth.org/problems/verification-failed"
    );
    assert!(body.get("result").is_none());
    assert_ne!(challenge_of(&body).id, challenge.id);
}

#[tokio::test]
async fn a_modern_client_gets_the_receipt_beside_the_server_meta() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-modern", Some("mpp")).await;
    let modern = |body: &Value| {
        let mut request = server.post(ENDPOINT).json(body);
        for (name, value) in [
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "execute_checkout"),
        ] {
            request = request.add_header(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        request
    };
    let challenged: TestResponse = modern(&call_body(&arguments, None)).await;
    challenged.assert_status_ok();
    let challenge = challenge_of(&challenged.json());

    let paid: Value = modern(&call_body(&arguments, Some(credential(&challenge, "ok"))))
        .await
        .json();

    let meta = &paid["result"]["_meta"];
    assert_eq!(meta[RECEIPT_KEY]["challengeId"], challenge.id.as_str());
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
}

#[tokio::test]
async fn other_payment_methods_are_not_challenged() {
    let (server, _) = server_with(Some(settings()));
    let mut arguments = ready_checkout(&server, "mcp-card", None).await;
    arguments["payment_intent"]["token_or_reference"] =
        json!(encode_json(&json!({ "payload": { "proof": "ok" } })).unwrap());

    let body = call(&server, &arguments, None).await;

    assert!(body.get("error").is_none(), "{body:#}");
    assert!(body["result"].get("_meta").is_none());
}

#[tokio::test]
async fn without_a_challenge_secret_an_mpp_tool_call_is_not_challenged() {
    let (server, payments) = server_with(None);
    let arguments = ready_checkout(&server, "mcp-unconfigured", Some("mpp")).await;

    let body = call(&server, &arguments, None).await;

    assert_ne!(body["error"]["code"], -32042);
    assert_eq!(payments.seen.lock().unwrap().as_slice(), ["pending"]);
}

#[tokio::test]
async fn other_tools_ignore_a_credential() {
    let (server, _) = server_with(Some(settings()));
    let body = call_body(
        &json!({ "query": "Test" }),
        Some(json!({ "anything": true })),
    );
    let mut body = body;
    body["params"]["name"] = json!("search_catalog_items");

    let response: Value = server.post(ENDPOINT).json(&body).await.json();

    assert!(response.get("error").is_none(), "{response:#}");
}

#[tokio::test]
async fn mcp_challenges_receipts_and_rejections_are_counted_per_transport() {
    let (server, _) = server_with(Some(settings()));
    let arguments = ready_checkout(&server, "mcp-metrics", Some("mpp")).await;
    let challenge = challenge_for(&server, &arguments).await;
    let paid = credential(&challenge, "ok");
    call(&server, &arguments, Some(paid.clone())).await;
    call(&server, &arguments, Some(paid)).await;

    let metrics = server.get("/metrics").await.text();

    for name in [
        "mpp_mcp_challenge_issued_total",
        "mpp_mcp_receipt_issued_total",
        "mpp_mcp_credential_rejected_invalid_challenge_total",
        "mpp_challenge_issued_total",
        "mpp_receipt_issued_total",
    ] {
        assert!(metrics.contains(name), "{name} missing from /metrics");
    }
}
