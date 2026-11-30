//! MCP `2026-07-28` Streamable HTTP transport rules, shared by every MCP
//! endpoint the orchestrator serves: Origin validation (DNS-rebinding
//! protection), the `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`
//! request headers, status codes for unknown methods and notifications, and
//! the back-compat path for `2025-11-25` and `2024-11-05` clients.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use orchestrator_http::mcp_transport::AllowedOrigins;
use orchestrator_http::{app, AppState};
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use serde_json::{json, Value};
use std::sync::Arc;

/// Every MCP endpoint; each test runs against all of them.
const ENDPOINTS: &[&str] = &["/api/v1/mcp/message", "/api/v1/ucp/mcp", "/api/v1/acp/mcp"];
const MODERN: &str = "2026-07-28";

fn state() -> AppState {
    AppState::new(orchestrator_api::OrchestratorFacade::new(
        Arc::new(MockCatalogProvider::default()),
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

fn server_allowing(origins: &str) -> TestServer {
    let origins = AllowedOrigins::parse(origins).expect("valid origin list");
    TestServer::new(app::app().with_state(state().with_mcp_allowed_origins(origins)))
}

fn rpc(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params })
}

async fn post(
    server: &TestServer,
    endpoint: &str,
    body: &Value,
    headers: &[(&str, &str)],
) -> TestResponse {
    let mut request = server.post(endpoint).json(body);
    for (name, value) in headers {
        request = request.add_header(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    request.await
}

/// Headers a conforming `2026-07-28` client sends for `method`.
fn modern(method: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![("mcp-protocol-version", MODERN), ("mcp-method", method)]
}

fn error_code(response: &TestResponse) -> i64 {
    let body: Value = response.json();
    body["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("no error in {body:#}"))
}

// --- Origin -------------------------------------------------------------

#[tokio::test]
async fn a_request_without_origin_is_served() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(&server, endpoint, &rpc("tools/list", json!({})), &[]).await;
        response.assert_status_ok();
    }
}

#[tokio::test]
async fn a_foreign_origin_is_refused_with_403_by_default() {
    let server = server();
    for endpoint in ENDPOINTS {
        let before = orchestrator_observability::get_count("mcp_transport_rejected_origin_total");
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[("origin", "https://attacker.example")],
        )
        .await;
        response.assert_status(StatusCode::FORBIDDEN);
        let body: Value = response.json();
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body.get("id").is_none(), "403 error carries no id: {body}");
        assert!(body["error"]["code"].is_i64());
        assert!(
            orchestrator_observability::get_count("mcp_transport_rejected_origin_total") > before,
            "{endpoint}: rejection is counted"
        );
    }
}

#[tokio::test]
async fn origin_is_checked_before_authentication() {
    let server = TestServer::new(app::app().with_state(state().production_mode(true)));
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[("origin", "http://localhost:3000")],
        )
        .await;
        response.assert_status(StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn a_listed_origin_is_served() {
    let server = server_allowing("https://agent.example.com, http://localhost:6274/");
    for endpoint in ENDPOINTS {
        for origin in ["https://agent.example.com", "HTTP://LOCALHOST:6274"] {
            let response = post(
                &server,
                endpoint,
                &rpc("tools/list", json!({})),
                &[("origin", origin)],
            )
            .await;
            response.assert_status_ok();
        }
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[("origin", "https://agent.example.com.attacker.example")],
        )
        .await;
        response.assert_status(StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn a_wildcard_allows_any_origin() {
    let server = server_allowing("*");
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[("origin", "https://anything.example")],
        )
        .await;
        response.assert_status_ok();
    }
}

#[test]
fn an_origin_list_rejects_entries_that_are_not_origins() {
    assert!(AllowedOrigins::parse("https://a.example/path").is_err());
    assert!(AllowedOrigins::parse("not a url").is_err());
    assert!(AllowedOrigins::parse("").unwrap().is_empty());
}

// --- MCP-Protocol-Version -------------------------------------------------

#[tokio::test]
async fn an_unsupported_protocol_version_is_400_with_32022() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[
                ("mcp-protocol-version", "1900-01-01"),
                ("mcp-method", "tools/list"),
            ],
        )
        .await;
        response.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = response.json();
        assert_eq!(body["error"]["code"], -32022);
        assert_eq!(body["error"]["data"]["requested"], "1900-01-01");
        assert!(body["error"]["data"]["supported"]
            .as_array()
            .unwrap()
            .contains(&json!(MODERN)));
    }
}

#[tokio::test]
async fn a_header_that_disagrees_with_meta_is_400_with_32020() {
    let server = server();
    let body = rpc(
        "tools/list",
        json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" } }),
    );
    for endpoint in ENDPOINTS {
        let response = post(&server, endpoint, &body, &modern("tools/list")).await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&response), -32020);
    }
}

#[tokio::test]
async fn a_modern_request_without_the_version_header_is_400_with_32020() {
    let server = server();
    let body = rpc(
        "tools/list",
        json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": MODERN } }),
    );
    for endpoint in ENDPOINTS {
        let response = post(&server, endpoint, &body, &[("mcp-method", "tools/list")]).await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&response), -32020);
    }
}

// --- Mcp-Method / Mcp-Name --------------------------------------------------

#[tokio::test]
async fn a_conforming_modern_request_is_served_as_a_complete_cacheable_result() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &modern("tools/list"),
        )
        .await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["id"], 7);
        assert_eq!(
            body["result"]["resultType"], "complete",
            "{endpoint}: {body:#}"
        );
        assert!(body["result"]["ttlMs"].is_u64(), "{endpoint}: {body:#}");
        assert!(
            ["public", "private"].contains(&body["result"]["cacheScope"].as_str().unwrap_or("")),
            "{endpoint}: {body:#}"
        );
        assert!(response.maybe_header("mcp-session-id").is_none());
    }
}

#[tokio::test]
async fn a_modern_request_without_mcp_method_is_400_with_32020() {
    let server = server();
    for endpoint in ENDPOINTS {
        let before =
            orchestrator_observability::get_count("mcp_transport_rejected_header_mismatch_total");
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[("mcp-protocol-version", MODERN)],
        )
        .await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&response), -32020);
        let body: Value = response.json();
        assert_eq!(body["id"], 7, "the error answers the request");
        assert!(
            orchestrator_observability::get_count("mcp_transport_rejected_header_mismatch_total")
                > before
        );
    }
}

#[tokio::test]
async fn an_mcp_method_that_disagrees_with_the_body_is_400_with_32020() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &modern("tools/call"),
        )
        .await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&response), -32020);
    }
}

#[tokio::test]
async fn tools_call_requires_a_matching_mcp_name() {
    let server = server();
    let body = rpc("tools/call", json!({ "name": "get_cart", "arguments": {} }));
    for endpoint in ENDPOINTS {
        let missing = post(&server, endpoint, &body, &modern("tools/call")).await;
        missing.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&missing), -32020);

        let mut headers = modern("tools/call");
        headers.push(("mcp-name", "get_order"));
        let wrong = post(&server, endpoint, &body, &headers).await;
        wrong.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&wrong), -32020);

        let mut headers = modern("tools/call");
        headers.push(("mcp-name", "get_cart"));
        let right = post(&server, endpoint, &body, &headers).await;
        assert_ne!(error_code(&right), -32020, "{endpoint}: plain name matches");

        // "get_cart" in the Base64 sentinel form a client may always use.
        let mut headers = modern("tools/call");
        headers.push(("mcp-name", "=?base64?Z2V0X2NhcnQ=?="));
        let encoded = post(&server, endpoint, &body, &headers).await;
        assert_ne!(
            error_code(&encoded),
            -32020,
            "{endpoint}: decoded name matches"
        );
    }
}

#[tokio::test]
async fn resources_read_requires_mcp_name_equal_to_the_uri() {
    let server = server();
    let body = rpc("resources/read", json!({ "uri": "cart://missing" }));
    let mut headers = modern("resources/read");
    headers.push(("mcp-name", "order://missing"));
    let wrong = post(&server, "/api/v1/mcp/message", &body, &headers).await;
    wrong.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&wrong), -32020);

    let mut headers = modern("resources/read");
    headers.push(("mcp-name", "cart://missing"));
    let right = post(&server, "/api/v1/mcp/message", &body, &headers).await;
    assert_ne!(right.status_code(), StatusCode::BAD_REQUEST);
}

// --- Status codes -----------------------------------------------------------

#[tokio::test]
async fn a_modern_unknown_method_is_404_with_32601() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("no/such", json!({})),
            &modern("no/such"),
        )
        .await;
        response.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(error_code(&response), -32601);
    }
}

#[tokio::test]
async fn a_legacy_unknown_method_keeps_its_200() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(&server, endpoint, &rpc("no/such", json!({})), &[]).await;
        response.assert_status_ok();
        assert_eq!(error_code(&response), -32601);
    }
}

#[tokio::test]
async fn a_notification_is_accepted_with_202_and_no_body() {
    let server = server();
    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    for endpoint in ENDPOINTS {
        for headers in [vec![], vec![("mcp-protocol-version", MODERN)]] {
            let response = post(&server, endpoint, &notification, &headers).await;
            response.assert_status(StatusCode::ACCEPTED);
            assert!(response.as_bytes().is_empty(), "{endpoint}: no body");
        }
    }
}

#[tokio::test]
async fn get_and_delete_are_405() {
    let server = server();
    for endpoint in ENDPOINTS {
        server
            .get(endpoint)
            .await
            .assert_status(StatusCode::METHOD_NOT_ALLOWED);
        server
            .delete(endpoint)
            .await
            .assert_status(StatusCode::METHOD_NOT_ALLOWED);
    }
}

// --- Back-compat ------------------------------------------------------------

#[tokio::test]
async fn legacy_clients_need_no_mcp_method_or_name() {
    let server = server();
    for endpoint in ENDPOINTS {
        for version in [None, Some("2025-11-25"), Some("2024-11-05")] {
            let headers: Vec<(&str, &str)> = version
                .map(|v| vec![("mcp-protocol-version", v)])
                .unwrap_or_default();
            let init = post(
                &server,
                endpoint,
                &rpc(
                    "initialize",
                    json!({ "protocolVersion": version.unwrap_or("2024-11-05") }),
                ),
                &[],
            )
            .await;
            init.assert_status_ok();
            let list = post(&server, endpoint, &rpc("tools/list", json!({})), &headers).await;
            list.assert_status_ok();
            let body: Value = list.json();
            assert!(
                body["result"]["tools"].is_array(),
                "{endpoint} {version:?}: {body:#}"
            );
            assert!(
                body["result"].get("resultType").is_none(),
                "legacy results unchanged"
            );
        }
    }
}

#[tokio::test]
async fn a_session_id_from_a_legacy_client_is_ignored() {
    let server = server();
    for endpoint in ENDPOINTS {
        let response = post(
            &server,
            endpoint,
            &rpc("tools/list", json!({})),
            &[
                ("mcp-session-id", "abc"),
                ("mcp-protocol-version", "2025-11-25"),
            ],
        )
        .await;
        response.assert_status_ok();
        assert!(response.maybe_header("mcp-session-id").is_none());
    }
}
