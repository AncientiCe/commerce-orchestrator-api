//! UCP platform profile negotiation (`UCP-Agent`) on the REST binding
//! (`/api/v1/ucp/*`) and the MCP binding (`meta["ucp-agent"].profile`).
//!
//! Profiles come from a stub fetcher, the way the Web Bot Auth tests stub key
//! discovery; the hardened HTTPS fetcher has its own unit tests.

mod common;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use common::ucp_schema::assert_valid;
use orchestrator_core::UCP_LATEST_VERSION;
use orchestrator_http::outbound::FetchError;
use orchestrator_http::ucp_negotiation::{NegotiationMode, ProfileFetcher, UcpNegotiator};
use orchestrator_http::{app, AppState};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const V: &str = UCP_LATEST_VERSION;
/// Declares checkout and cart, but not fulfillment, discount, catalog or order.
const CHECKOUT_ONLY: &str = "https://platform.example/profiles/checkout-only.json";
/// Declares cart only.
const CART_ONLY: &str = "https://platform.example/profiles/cart-only.json";
/// Declares everything at a version this business does not support.
const FUTURE: &str = "https://platform.example/profiles/future.json";
const MALFORMED: &str = "https://platform.example/profiles/malformed.json";
const UNREACHABLE: &str = "https://platform.example/profiles/down.json";
/// Declares checkout, cart and the Payment Authentication extension.
const WITH_PAYMENT_AUTHENTICATION: &str =
    "https://platform.example/profiles/payment-authentication.json";
const PAYMENT_AUTHENTICATION: &str = "dev.ucp.common.payment.authentication";
const CHALLENGE: &str = "dev.ucp.common.payment.three_ds_challenge";

fn capability(name: &str, extends: Option<&[&str]>) -> (String, Value) {
    let mut entry = json!({
        "version": V,
        "spec": format!("https://ucp.dev/{V}/specification/overview"),
        "schema": format!("https://ucp.dev/{V}/schemas/{name}.json"),
    });
    if let Some(parents) = extends {
        entry["extends"] = json!(parents);
    }
    (name.to_string(), json!([entry]))
}

fn platform_profile(version: &str, capabilities: &[(String, Value)]) -> Value {
    json!({
        "ucp": {
            "version": version,
            "services": {
                "dev.ucp.shopping": [{
                    "version": version,
                    "spec": format!("https://ucp.dev/{version}/specification/overview"),
                    "transport": "rest",
                    "schema": format!("https://ucp.dev/{version}/services/shopping/rest.openapi.json"),
                }]
            },
            "capabilities": capabilities.iter().cloned().collect::<serde_json::Map<_, _>>(),
            "payment_handlers": {},
        }
    })
}

fn checkout_only() -> Value {
    platform_profile(
        V,
        &[
            capability("dev.ucp.shopping.checkout", None),
            capability("dev.ucp.shopping.cart", None),
        ],
    )
}

/// Serves the platform profiles above and counts fetches.
struct Profiles {
    fetches: AtomicUsize,
}

#[async_trait::async_trait]
impl ProfileFetcher for Profiles {
    async fn fetch(&self, url: &url::Url) -> Result<(Vec<u8>, u64), FetchError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let document = match url.as_str() {
            CHECKOUT_ONLY => checkout_only(),
            WITH_PAYMENT_AUTHENTICATION => platform_profile(
                V,
                &[
                    capability("dev.ucp.shopping.checkout", None),
                    capability("dev.ucp.shopping.cart", None),
                    capability(PAYMENT_AUTHENTICATION, Some(&["dev.ucp.shopping.checkout"])),
                ],
            ),
            CART_ONLY => platform_profile(V, &[capability("dev.ucp.shopping.cart", None)]),
            FUTURE => platform_profile("2099-01-01", &[]),
            MALFORMED => json!({ "ucp": { "version": V } }),
            UNREACHABLE => return Err(FetchError::Unreachable),
            _ => return Err(FetchError::Status(404)),
        };
        Ok((document.to_string().into_bytes(), 300))
    }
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

struct Fixture {
    server: TestServer,
    profiles: Arc<Profiles>,
}

fn fixture(mode: NegotiationMode) -> Fixture {
    let profiles = Arc::new(Profiles {
        fetches: AtomicUsize::new(0),
    });
    let state = AppState::new(facade())
        .with_default_merchant_id("m1".to_string())
        .with_catalog_currency("USD".to_string())
        .with_ucp_negotiation(Arc::new(UcpNegotiator::new(mode, profiles.clone())));
    let router = app::signed_router(app::app(), state.clone()).with_state(state);
    Fixture {
        server: TestServer::new(router),
        profiles,
    }
}

fn agent(profile: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("profile=\"{profile}\"")).unwrap()
}

const UCP_AGENT: HeaderName = HeaderName::from_static("ucp-agent");

fn cart_body() -> Value {
    json!({ "currency": "USD", "line_items": [{ "item": { "id": "SKU-1" }, "quantity": 1 }] })
}

async fn rest_create(server: &TestServer, path: &str, profile: Option<&str>) -> TestResponse {
    let mut request = server.post(path).json(&cart_body());
    if let Some(profile) = profile {
        request = request.add_header(UCP_AGENT, agent(profile));
    }
    request.await
}

async fn mcp_call(
    server: &TestServer,
    tool: &str,
    profile: Option<&str>,
    arguments: Value,
) -> TestResponse {
    let mut arguments = arguments;
    arguments["meta"] = match profile {
        Some(profile) => json!({ "ucp-agent": { "profile": profile } }),
        None => json!({}),
    };
    server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .await
}

fn capability_names(body: &Value) -> Vec<String> {
    body["ucp"]["capabilities"]
        .as_object()
        .map(|c| c.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn the_test_platform_profiles_are_valid_platform_profiles() {
    assert_valid("profile.json#/$defs/platform_schema", &checkout_only());
    assert_valid(
        "profile.json#/$defs/platform_schema",
        &platform_profile(V, &[capability("dev.ucp.shopping.cart", None)]),
    );
}

#[tokio::test]
async fn rest_responses_list_only_negotiated_capabilities() {
    let f = fixture(NegotiationMode::Strict);
    let response = rest_create(
        &f.server,
        "/api/v1/ucp/checkout-sessions",
        Some(CHECKOUT_ONLY),
    )
    .await;
    response.assert_status_ok();
    let body: Value = response.json();
    // Fulfillment extends checkout and cart, but the platform did not declare it.
    assert_eq!(capability_names(&body), vec!["dev.ucp.shopping.checkout"]);
    assert_eq!(body["ucp"]["version"], V);
    assert_valid("shopping/checkout.json", &body);
}

#[tokio::test]
async fn an_unnegotiated_deployment_lists_every_capability() {
    let f = fixture(NegotiationMode::Off);
    let response = rest_create(
        &f.server,
        "/api/v1/ucp/checkout-sessions",
        Some(CHECKOUT_ONLY),
    )
    .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(capability_names(&body).contains(&"dev.ucp.shopping.fulfillment".to_string()));
    assert_eq!(
        f.profiles.fetches.load(Ordering::SeqCst),
        0,
        "off never fetches"
    );
}

#[tokio::test]
async fn strict_rest_refuses_each_negotiation_failure_with_the_specified_status() {
    let f = fixture(NegotiationMode::Strict);
    for (profile, status, code) in [
        (None, StatusCode::BAD_REQUEST, "invalid_profile_url"),
        (
            Some("http://platform.example/p.json"),
            StatusCode::BAD_REQUEST,
            "invalid_profile_url",
        ),
        (
            Some(UNREACHABLE),
            StatusCode::FAILED_DEPENDENCY,
            "profile_unreachable",
        ),
        (
            Some(MALFORMED),
            StatusCode::UNPROCESSABLE_ENTITY,
            "profile_malformed",
        ),
        (
            Some(FUTURE),
            StatusCode::UNPROCESSABLE_ENTITY,
            "version_unsupported",
        ),
    ] {
        let response = rest_create(&f.server, "/api/v1/ucp/carts", profile).await;
        assert_eq!(response.status_code(), status, "{profile:?}");
        let body: Value = response.json();
        assert_eq!(body["code"], code, "{profile:?}: {body}");
        assert!(body["content"].as_str().is_some_and(|c| !c.is_empty()));
    }
}

#[tokio::test]
async fn a_malformed_ucp_agent_header_is_an_invalid_profile_url() {
    let f = fixture(NegotiationMode::Strict);
    let response = f
        .server
        .post("/api/v1/ucp/carts")
        .add_header(UCP_AGENT, HeaderValue::from_static("profile=unquoted"))
        .json(&cart_body())
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(response.json::<Value>()["code"], "invalid_profile_url");
}

#[tokio::test]
async fn an_operation_outside_the_intersection_is_capabilities_incompatible() {
    let f = fixture(NegotiationMode::Strict);
    let response = rest_create(&f.server, "/api/v1/ucp/checkout-sessions", Some(CART_ONLY)).await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["ucp"]["status"], "error");
    assert_eq!(body["messages"][0]["code"], "capabilities_incompatible");
    assert_eq!(body["messages"][0]["severity"], "unrecoverable");
    assert_valid("common/types/error_response.json", &body);

    // The cart itself is negotiated.
    rest_create(&f.server, "/api/v1/ucp/carts", Some(CART_ONLY))
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn lenient_rest_proceeds_without_negotiation_when_it_fails() {
    let f = fixture(NegotiationMode::Lenient);
    for profile in [None, Some(UNREACHABLE), Some(FUTURE)] {
        let response = rest_create(&f.server, "/api/v1/ucp/checkout-sessions", profile).await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert!(
            capability_names(&body).contains(&"dev.ucp.shopping.fulfillment".to_string()),
            "{profile:?}"
        );
    }
    // A profile that does negotiate still narrows the response.
    let body: Value = rest_create(
        &f.server,
        "/api/v1/ucp/checkout-sessions",
        Some(CHECKOUT_ONLY),
    )
    .await
    .json();
    assert_eq!(capability_names(&body), vec!["dev.ucp.shopping.checkout"]);
}

#[tokio::test]
async fn profiles_are_fetched_once_and_then_served_from_the_cache() {
    let f = fixture(NegotiationMode::Strict);
    for _ in 0..3 {
        rest_create(&f.server, "/api/v1/ucp/carts", Some(CHECKOUT_ONLY))
            .await
            .assert_status_ok();
        let response = mcp_call(
            &f.server,
            "create_cart",
            Some(CHECKOUT_ONLY),
            json!({ "cart": cart_body() }),
        )
        .await;
        response.assert_status_ok();
    }
    assert_eq!(f.profiles.fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_reports_negotiation_failures_as_discovery_errors() {
    let f = fixture(NegotiationMode::Strict);
    for (profile, status, code) in [
        (
            Some("http://platform.example/p.json"),
            StatusCode::BAD_REQUEST,
            "invalid_profile_url",
        ),
        (
            Some(UNREACHABLE),
            StatusCode::FAILED_DEPENDENCY,
            "profile_unreachable",
        ),
        (
            Some(MALFORMED),
            StatusCode::UNPROCESSABLE_ENTITY,
            "profile_malformed",
        ),
        (
            Some(FUTURE),
            StatusCode::UNPROCESSABLE_ENTITY,
            "version_unsupported",
        ),
    ] {
        let response = mcp_call(
            &f.server,
            "create_cart",
            profile,
            json!({ "cart": cart_body() }),
        )
        .await;
        assert_eq!(response.status_code(), status, "{profile:?}");
        let body: Value = response.json();
        assert_eq!(body["error"]["code"], -32001, "{profile:?}: {body}");
        assert_eq!(body["error"]["data"]["code"], code, "{profile:?}");
    }
}

#[tokio::test]
async fn mcp_reports_capabilities_incompatible_as_a_result() {
    let f = fixture(NegotiationMode::Strict);
    let response = mcp_call(
        &f.server,
        "create_checkout",
        Some(CART_ONLY),
        json!({ "checkout": cart_body() }),
    )
    .await;
    response.assert_status_ok();
    let body: Value = response.json();
    let payload = &body["result"]["structuredContent"];
    assert_eq!(payload["ucp"]["status"], "error");
    assert_eq!(payload["messages"][0]["code"], "capabilities_incompatible");
    assert_valid("common/types/error_response.json", payload);
}

#[tokio::test]
async fn rest_and_mcp_negotiate_the_same_capabilities() {
    let f = fixture(NegotiationMode::Strict);
    let rest: Value = rest_create(
        &f.server,
        "/api/v1/ucp/checkout-sessions",
        Some(CHECKOUT_ONLY),
    )
    .await
    .json();
    let mcp: Value = mcp_call(
        &f.server,
        "create_checkout",
        Some(CHECKOUT_ONLY),
        json!({ "checkout": cart_body() }),
    )
    .await
    .json();
    let mcp = &mcp["result"]["structuredContent"];
    assert_eq!(rest["ucp"]["capabilities"], mcp["ucp"]["capabilities"]);
    assert_eq!(capability_names(mcp), vec!["dev.ucp.shopping.checkout"]);

    // A catalog call: neither side negotiated a catalog capability.
    let catalog: Value = mcp_call(
        &f.server,
        "search_catalog",
        Some(CHECKOUT_ONLY),
        json!({ "catalog": { "query": "Test" } }),
    )
    .await
    .json();
    assert_eq!(
        catalog["result"]["structuredContent"]["messages"][0]["code"],
        "capabilities_incompatible"
    );
    let catalog = f
        .server
        .post("/api/v1/ucp/catalog/search")
        .add_header(UCP_AGENT, agent(CHECKOUT_ONLY))
        .json(&json!({ "query": "Test" }))
        .await;
    catalog.assert_status_ok();
    assert_eq!(
        catalog.json::<Value>()["messages"][0]["code"],
        "capabilities_incompatible"
    );
}

#[tokio::test]
async fn negotiation_is_counted_timed_and_labelled_by_outcome() {
    let f = fixture(NegotiationMode::Strict);
    let operation = |name: &str, status: &str| {
        format!("orchestrator_operation_calls_total{{operation=\"{name}\",status=\"{status}\"}}")
    };
    let count = |text: &str, series: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(series))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v as u64)
            .unwrap_or(0)
    };
    let before = orchestrator_observability::render_prometheus().unwrap();
    rest_create(&f.server, "/api/v1/ucp/carts", Some(CHECKOUT_ONLY)).await;
    rest_create(&f.server, "/api/v1/ucp/carts", Some(FUTURE)).await;
    mcp_call(
        &f.server,
        "create_cart",
        Some(UNREACHABLE),
        json!({ "cart": cart_body() }),
    )
    .await;
    let after = orchestrator_observability::render_prometheus().unwrap();
    for (series, at_least) in [
        (operation("ucp_negotiation_rest", "negotiated"), 1),
        (operation("ucp_negotiation_rest", "version_unsupported"), 1),
        (operation("ucp_negotiation_mcp", "profile_unreachable"), 1),
        (operation("ucp_profile_fetch", "success"), 1),
        (operation("ucp_profile_fetch", "unreachable"), 1),
    ] {
        assert!(
            count(&after, &series) >= count(&before, &series) + at_least,
            "{series} not recorded"
        );
    }
    assert!(after
        .contains("orchestrator_operation_latency_seconds_count{operation=\"ucp_profile_fetch\""));
}

#[tokio::test]
async fn unauthenticated_requests_never_trigger_a_profile_fetch() {
    struct Nobody;
    impl orchestrator_api::AuthnResolver for Nobody {
        fn resolve_bearer(&self, _: &str) -> Option<orchestrator_api::AuthContext> {
            None
        }
    }
    let profiles = Arc::new(Profiles {
        fetches: AtomicUsize::new(0),
    });
    let state = AppState::new(facade())
        .production_mode(true)
        .with_authn(Arc::new(Nobody))
        .with_ucp_negotiation(Arc::new(UcpNegotiator::new(
            NegotiationMode::Strict,
            profiles.clone(),
        )));
    let server = TestServer::new(app::signed_router(app::app(), state.clone()).with_state(state));
    rest_create(&server, "/api/v1/ucp/carts", Some(CHECKOUT_ONLY))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    mcp_call(
        &server,
        "create_cart",
        Some(CHECKOUT_ONLY),
        json!({ "cart": cart_body() }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(profiles.fetches.load(Ordering::SeqCst), 0);
}

/// A checkout over MCP for `profile`, completed with a 3DS2 token that never
/// finishes; returns the complete result and the checkout id.
async fn mcp_three_ds_checkout(server: &TestServer, profile: &str) -> (Value, String) {
    let created: Value = mcp_call(
        server,
        "create_checkout",
        Some(profile),
        json!({ "checkout": cart_body() }),
    )
    .await
    .json();
    let id = created["result"]["structuredContent"]["id"]
        .as_str()
        .expect("checkout id")
        .to_string();
    let mut arguments = json!({
        "id": id,
        "checkout": { "payment": { "instruments": [{
            "id": "pi_1", "handler_id": "card", "type": "card",
            "credential": { "type": "token", "token": "tok_3ds_pending" }
        }] } }
    });
    arguments["meta"] = json!({
        "ucp-agent": { "profile": profile },
        "idempotency-key": uuid::Uuid::new_v4().to_string(),
    });
    let completed: Value = f_post(server, "complete_checkout", arguments).await;
    (completed["result"]["structuredContent"].clone(), id)
}

async fn f_post(server: &TestServer, tool: &str, arguments: Value) -> Value {
    server
        .post("/api/v1/ucp/mcp")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .await
        .json()
}

#[tokio::test]
async fn payment_actions_are_sent_when_the_extension_is_negotiated() {
    let f = fixture(NegotiationMode::Strict);
    let (completed, _) = mcp_three_ds_checkout(&f.server, WITH_PAYMENT_AUTHENTICATION).await;
    assert_eq!(completed["status"], "complete_in_progress");
    assert!(completed["actions"][CHALLENGE].is_array(), "{completed:#}");
    assert!(capability_names(&completed).contains(&PAYMENT_AUTHENTICATION.to_string()));
}

#[tokio::test]
async fn payment_actions_are_withheld_when_the_extension_is_not_negotiated() {
    for mode in [NegotiationMode::Strict, NegotiationMode::Lenient] {
        let f = fixture(mode);
        let (completed, id) = mcp_three_ds_checkout(&f.server, CHECKOUT_ONLY).await;
        assert!(
            completed.get("actions").is_none(),
            "{mode:?}: {completed:#}"
        );
        assert_ne!(completed["status"], "complete_in_progress");
        assert_eq!(completed["messages"][0]["code"], "payment_failed");
        assert_valid("shopping/checkout.json", &completed);

        let fetched: Value = f
            .server
            .get(&format!("/api/v1/ucp/checkout-sessions/{id}"))
            .add_header(UCP_AGENT, agent(CHECKOUT_ONLY))
            .await
            .json();
        assert!(
            fetched.get("actions").is_none(),
            "{mode:?} REST: {fetched:#}"
        );
        assert_eq!(fetched["messages"][0]["code"], "payment_failed");
    }
}

#[tokio::test]
async fn a_lenient_fallback_does_not_send_payment_actions_either() {
    let f = fixture(NegotiationMode::Lenient);
    let (completed, _) = mcp_three_ds_checkout(&f.server, UNREACHABLE).await;
    assert!(completed.get("actions").is_none(), "{completed:#}");
    assert_eq!(completed["messages"][0]["code"], "payment_failed");
}
