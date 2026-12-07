//! A2A 1.0: the Agent Card at `/.well-known/agent-card.json` and the HTTP+JSON
//! binding (`POST /message:send`, task operations) under `/api/v1/a2a`.

use axum_test::{TestRequest, TestServer};
use orchestrator_http::{app, AppState, StaticTokenAuthnResolver};
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockIdentityLinkProvider, MockPaymentProvider,
    MockPricingProvider, MockReceiptProvider, MockTaxProvider,
};
use std::sync::Arc;

const BASE: &str = "https://orchestrator.example.com";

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

fn server_for(state: AppState) -> TestServer {
    TestServer::new(app::app().with_state(state.with_discovery_base_url(BASE.to_string())))
}

fn server() -> TestServer {
    server_for(AppState::new(facade()))
}

async fn agent_card(server: &TestServer) -> serde_json::Value {
    let response = server.get("/.well-known/agent-card.json").await;
    response.assert_status_ok();
    response.json()
}

#[tokio::test]
async fn the_agent_card_has_every_required_field() {
    let card = agent_card(&server()).await;
    for field in [
        "name",
        "description",
        "supportedInterfaces",
        "version",
        "capabilities",
        "defaultInputModes",
        "defaultOutputModes",
        "skills",
    ] {
        assert!(card.get(field).is_some(), "AgentCard.{field} is required");
    }
    assert_eq!(
        card["supportedInterfaces"],
        serde_json::json!([
            {
                "url": format!("{BASE}/api/v1/a2a"),
                "protocolBinding": "HTTP+JSON",
                "protocolVersion": "1.0",
            },
            {
                "url": format!("{BASE}/api/v1/a2a/jsonrpc"),
                "protocolBinding": "JSONRPC",
                "protocolVersion": "1.0",
            },
            {
                "url": format!("{BASE}/api/v1/a2a/jsonrpc"),
                "protocolBinding": "JSONRPC",
                "protocolVersion": "0.3",
            },
        ])
    );
    assert_eq!(card["capabilities"]["streaming"], true);
    assert_eq!(card["capabilities"]["extendedAgentCard"], false);
    assert_eq!(card["capabilities"]["pushNotifications"], false);
    assert_eq!(
        card["defaultInputModes"],
        serde_json::json!(["application/json"])
    );
    for skill in card["skills"].as_array().unwrap() {
        for field in ["id", "name", "description", "tags"] {
            assert!(skill.get(field).is_some(), "AgentSkill.{field} is required");
        }
    }
}

#[tokio::test]
async fn the_agent_card_lists_only_skills_this_deployment_can_run() {
    let ids = |card: &serde_json::Value| -> Vec<String> {
        card["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect()
    };
    let bare = agent_card(&server()).await;
    assert_eq!(
        ids(&bare),
        vec!["cart", "checkout", "order-lookup", "ucp-checkout"]
    );

    let with_identity = agent_card(&server_for(AppState::new(
        facade().with_identity_link_provider(Arc::new(MockIdentityLinkProvider)),
    )))
    .await;
    assert!(ids(&with_identity).contains(&"identity-linking".to_string()));
}

#[tokio::test]
async fn the_agent_card_declares_bearer_auth_when_the_deployment_requires_it() {
    let open = agent_card(&server()).await;
    assert!(open.get("securityRequirements").is_none());

    let resolver = Arc::new(StaticTokenAuthnResolver::new(
        "test-token".to_string(),
        "tenant-1".to_string(),
        "caller-1".to_string(),
    ));
    let secured = agent_card(&server_for(
        AppState::new(facade())
            .production_mode(true)
            .with_authn(resolver),
    ))
    .await;
    assert_eq!(
        secured["securitySchemes"]["bearer"]["httpAuthSecurityScheme"]["scheme"],
        "Bearer"
    );
    assert_eq!(
        secured["securityRequirements"],
        serde_json::json!([{ "schemes": { "bearer": { "list": [] } } }])
    );
}

#[tokio::test]
async fn ucp_discovery_points_at_the_agent_card() {
    let profile: serde_json::Value = server().get("/.well-known/ucp").await.json();
    assert_eq!(
        profile["orchestrator"]["a2a_agent_card"],
        format!("{BASE}/.well-known/agent-card.json")
    );
}

fn send(server: &TestServer, body: serde_json::Value) -> TestRequest {
    server
        .post("/api/v1/a2a/message:send")
        .add_header("a2a-version", "1.0")
        .add_header("content-type", "application/a2a+json")
        .bytes(serde_json::to_vec(&body).unwrap().into())
}

fn message(context_id: Option<&str>, data: serde_json::Value) -> serde_json::Value {
    let mut message = serde_json::json!({
        "messageId": "msg-1",
        "role": "ROLE_USER",
        "parts": [{ "data": data, "mediaType": "application/json" }],
    });
    if let Some(context_id) = context_id {
        message["contextId"] = context_id.into();
    }
    serde_json::json!({ "message": message })
}

fn create_cart_data() -> serde_json::Value {
    serde_json::json!({
        "capability": "dev.ucp.shopping.checkout",
        "payload": { "command": { "kind": "create_cart", "merchant_id": "m1", "currency": "USD" } },
    })
}

fn reason(body: &serde_json::Value) -> &str {
    body["error"]["details"][0]["reason"]
        .as_str()
        .unwrap_or_default()
}

#[tokio::test]
async fn send_message_runs_a_cart_command_and_replies_with_an_agent_message() {
    let response = send(&server(), message(Some("ctx-7"), create_cart_data())).await;
    response.assert_status_ok();
    assert_eq!(
        response.headers()["content-type"].to_str().unwrap(),
        "application/a2a+json"
    );
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    let reply = &body["message"];
    assert_eq!(reply["role"], "ROLE_AGENT");
    assert_eq!(reply["contextId"], "ctx-7");
    assert!(reply["messageId"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(reply["parts"][0]["mediaType"], "application/json");
    assert!(reply["parts"][0]["data"]["cart_id"].is_string());
}

#[tokio::test]
async fn send_message_threads_a_whole_cart_through_one_context() {
    let server = server();
    let created: serde_json::Value = serde_json::from_slice(
        send(&server, message(None, create_cart_data()))
            .await
            .as_bytes(),
    )
    .unwrap();
    let context_id = created["message"]["contextId"]
        .as_str()
        .unwrap()
        .to_string();
    let cart_id = created["message"]["parts"][0]["data"]["cart_id"]
        .as_str()
        .unwrap();

    let added = send(
        &server,
        message(
            Some(&context_id),
            serde_json::json!({
                "capability": "dev.ucp.shopping.checkout",
                "payload": {
                    "command": { "kind": "add_item", "item_id": "SKU-1", "quantity": 2 },
                    "cart_id": cart_id,
                },
            }),
        ),
    )
    .await;
    added.assert_status_ok();
    let added: serde_json::Value = serde_json::from_slice(added.as_bytes()).unwrap();
    assert_eq!(added["message"]["contextId"], context_id);
    assert_eq!(added["message"]["parts"][0]["data"]["subtotal_minor"], 2000);
}

#[tokio::test]
async fn send_message_requires_a2a_version_1_0() {
    let server = server();
    for version in [None, Some("0.3")] {
        let mut request = server
            .post("/api/v1/a2a/message:send")
            .json(&message(None, create_cart_data()));
        if let Some(version) = version {
            request = request.add_header("a2a-version", version);
        }
        let response = request.await;
        assert_eq!(response.status_code().as_u16(), 400, "{version:?}");
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
        assert_eq!(reason(&body), "VERSION_NOT_SUPPORTED");
        assert_eq!(body["error"]["details"][0]["domain"], "a2a-protocol.org");
    }
}

#[tokio::test]
async fn send_message_without_a_data_part_is_invalid() {
    let response = send(
        &server(),
        serde_json::json!({
            "message": { "messageId": "m", "role": "ROLE_USER", "parts": [{ "text": "buy socks" }] }
        }),
    )
    .await;
    assert_eq!(response.status_code().as_u16(), 400);
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(body["error"]["status"], "INVALID_ARGUMENT");
    assert_eq!(reason(&body), "INVALID_PARAMS");
}

#[tokio::test]
async fn orchestrator_errors_keep_their_http_status_in_a2a_error_shape() {
    let response = send(
        &server(),
        message(
            None,
            serde_json::json!({
                "capability": "dev.ucp.order.query",
                "payload": { "order_id": "ord_missing" },
            }),
        ),
    )
    .await;
    assert_eq!(response.status_code().as_u16(), 404);
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(body["error"]["code"], 404);
    assert_eq!(body["error"]["status"], "NOT_FOUND");
}

#[tokio::test]
async fn tasks_are_never_created_so_task_operations_report_not_found() {
    let server = server();
    for response in [
        server
            .get("/api/v1/a2a/tasks/task-1")
            .add_header("a2a-version", "1.0")
            .await,
        server
            .post("/api/v1/a2a/tasks/task-1:cancel")
            .add_header("a2a-version", "1.0")
            .await,
        // SubscribeToTask: the spec text says POST, a2a.proto says GET.
        server
            .post("/api/v1/a2a/tasks/task-1:subscribe")
            .add_header("a2a-version", "1.0")
            .await,
        server
            .get("/api/v1/a2a/tasks/task-1:subscribe")
            .add_header("a2a-version", "1.0")
            .await,
    ] {
        assert_eq!(response.status_code().as_u16(), 404);
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
        assert_eq!(reason(&body), "TASK_NOT_FOUND");
    }
}

#[tokio::test]
async fn the_legacy_envelope_routes_still_work() {
    server()
        .post("/api/v1/a2a/cart")
        .json(&create_cart_data())
        .await
        .assert_status_ok();
}

fn stream(server: &TestServer, body: serde_json::Value) -> TestRequest {
    server
        .post("/api/v1/a2a/message:stream")
        .add_header("a2a-version", "1.0")
        .add_header("content-type", "application/a2a+json")
        .bytes(serde_json::to_vec(&body).unwrap().into())
}

/// The `data:` payloads of an SSE body, one per event.
fn sse_events(body: &str) -> Vec<serde_json::Value> {
    body.split("\n\n")
        .filter(|event| !event.trim().is_empty())
        .map(|event| {
            let data: String = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect();
            serde_json::from_str(&data).unwrap_or_else(|e| panic!("event {event:?}: {e}"))
        })
        .collect()
}

#[tokio::test]
async fn send_streaming_message_streams_exactly_one_agent_message_then_closes() {
    let response = stream(&server(), message(Some("ctx-s"), create_cart_data())).await;
    response.assert_status_ok();
    assert!(response.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let events = sse_events(&response.text());
    assert_eq!(
        events.len(),
        1,
        "a Message stream holds exactly one Message"
    );
    let event = &events[0];
    assert_eq!(
        event.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["message"],
        "a StreamResponse sets exactly one payload"
    );
    let reply = &event["message"];
    assert_eq!(reply["role"], "ROLE_AGENT");
    assert_eq!(reply["contextId"], "ctx-s");
    assert!(reply["parts"][0]["data"]["cart_id"].is_string());
}

#[tokio::test]
async fn send_streaming_message_reports_failures_before_the_stream_opens() {
    let server = server();
    let wrong_version = server
        .post("/api/v1/a2a/message:stream")
        .add_header("a2a-version", "0.3")
        .json(&message(None, create_cart_data()))
        .await;
    assert_eq!(wrong_version.status_code().as_u16(), 400);
    let body: serde_json::Value = serde_json::from_slice(wrong_version.as_bytes()).unwrap();
    assert_eq!(reason(&body), "VERSION_NOT_SUPPORTED");

    let missing = stream(
        &server,
        message(
            None,
            serde_json::json!({
                "capability": "dev.ucp.order.query",
                "payload": { "order_id": "ord_missing" },
            }),
        ),
    )
    .await;
    assert_eq!(missing.status_code().as_u16(), 404);
    assert_eq!(
        missing.headers()["content-type"].to_str().unwrap(),
        "application/a2a+json"
    );
}

#[tokio::test]
async fn streams_are_counted_timed_and_tracked_as_open_streams() {
    let server = server();
    stream(&server, message(None, create_cart_data()))
        .await
        .assert_status_ok();
    let metrics = server.get("/metrics").await.text();
    assert!(
        metrics.contains(
            r#"orchestrator_operation_calls_total{operation="a2a_send_streaming_message",status="success"}"#
        ),
        "{metrics}"
    );
    assert!(metrics.contains(
        r#"orchestrator_operation_latency_seconds_count{operation="a2a_send_streaming_message",status="success"}"#
    ));
    assert!(metrics.contains(r#"orchestrator_open_streams{stream="a2a_message_stream"}"#));
}

#[tokio::test]
async fn push_notification_configs_are_not_supported() {
    let server = server();
    for response in [
        server
            .post("/api/v1/a2a/tasks/task-1/pushNotificationConfigs")
            .add_header("a2a-version", "1.0")
            .json(&serde_json::json!({ "url": "https://client.example/hook" }))
            .await,
        server
            .get("/api/v1/a2a/tasks/task-1/pushNotificationConfigs")
            .add_header("a2a-version", "1.0")
            .await,
        server
            .get("/api/v1/a2a/tasks/task-1/pushNotificationConfigs/cfg-1")
            .add_header("a2a-version", "1.0")
            .await,
        server
            .delete("/api/v1/a2a/tasks/task-1/pushNotificationConfigs/cfg-1")
            .add_header("a2a-version", "1.0")
            .await,
    ] {
        assert_eq!(response.status_code().as_u16(), 400);
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
        assert_eq!(reason(&body), "PUSH_NOTIFICATION_NOT_SUPPORTED");
        assert_eq!(body["error"]["status"], "FAILED_PRECONDITION");
    }
}

#[tokio::test]
async fn the_extended_agent_card_is_not_offered() {
    let response = server()
        .get("/api/v1/a2a/extendedAgentCard")
        .add_header("a2a-version", "1.0")
        .await;
    assert_eq!(response.status_code().as_u16(), 400);
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(reason(&body), "UNSUPPORTED_OPERATION");
}

#[tokio::test]
async fn list_tasks_is_always_empty() {
    let response = server()
        .get("/api/v1/a2a/tasks")
        .add_header("a2a-version", "1.0")
        .await;
    response.assert_status_ok();
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(body["tasks"], serde_json::json!([]));
}

fn rpc(method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params })
}

fn jsonrpc(server: &TestServer, version: Option<&str>, body: serde_json::Value) -> TestRequest {
    let request = server.post("/api/v1/a2a/jsonrpc").json(&body);
    match version {
        Some(version) => request.add_header("a2a-version", version.to_string()),
        None => request,
    }
}

fn legacy_message(data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "message": {
            "kind": "message",
            "messageId": "msg-03",
            "role": "user",
            "parts": [{ "kind": "data", "data": data }],
        }
    })
}

async fn rpc_error_code(
    server: &TestServer,
    version: Option<&str>,
    body: serde_json::Value,
) -> i64 {
    let response = jsonrpc(server, version, body.clone()).await;
    let reply: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(reply["jsonrpc"], "2.0");
    reply["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("{body}: expected an error, got {reply:#}"))
}

#[tokio::test]
async fn jsonrpc_send_message_answers_with_an_agent_message() {
    let response = jsonrpc(
        &server(),
        Some("1.0"),
        rpc("SendMessage", message(Some("ctx-r"), create_cart_data())),
    )
    .await;
    response.assert_status_ok();
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(body["id"], 7);
    let reply = &body["result"]["message"];
    assert_eq!(reply["role"], "ROLE_AGENT");
    assert_eq!(reply["contextId"], "ctx-r");
    assert!(reply["parts"][0]["data"]["cart_id"].is_string());
}

#[tokio::test]
async fn jsonrpc_send_streaming_message_wraps_the_one_event_in_a_response() {
    let response = jsonrpc(
        &server(),
        Some("1.0"),
        rpc("SendStreamingMessage", message(None, create_cart_data())),
    )
    .await;
    response.assert_status_ok();
    assert!(response.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let events = sse_events(&response.text());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["jsonrpc"], "2.0");
    assert_eq!(events[0]["id"], 7);
    assert_eq!(events[0]["result"]["message"]["role"], "ROLE_AGENT");
}

#[tokio::test]
async fn jsonrpc_speaks_the_a2a_0_3_message_shape_on_message_send() {
    let server = server();
    let response = jsonrpc(
        &server,
        None,
        rpc("message/send", legacy_message(create_cart_data())),
    )
    .await;
    response.assert_status_ok();
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    let reply = &body["result"];
    assert_eq!(reply["kind"], "message");
    assert_eq!(reply["role"], "agent");
    assert!(reply["contextId"].is_string());
    assert_eq!(reply["parts"][0]["kind"], "data");
    assert!(reply["parts"][0]["data"]["cart_id"].is_string());

    let streamed = jsonrpc(
        &server,
        None,
        rpc("message/stream", legacy_message(create_cart_data())),
    )
    .await;
    let events = sse_events(&streamed.text());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["result"]["kind"], "message");
}

#[tokio::test]
async fn jsonrpc_errors_use_the_a2a_error_codes() {
    let server = server();
    let task = serde_json::json!({ "id": "task-1" });
    for (version, body, code) in [
        (Some("1.0"), rpc("GetTask", task.clone()), -32001),
        (Some("1.0"), rpc("CancelTask", task.clone()), -32001),
        (Some("1.0"), rpc("SubscribeToTask", task.clone()), -32001),
        (None, rpc("tasks/get", task.clone()), -32001),
        (
            Some("1.0"),
            rpc(
                "CreateTaskPushNotificationConfig",
                serde_json::json!({ "taskId": "task-1" }),
            ),
            -32003,
        ),
        (
            Some("1.0"),
            rpc("GetExtendedAgentCard", serde_json::json!({})),
            -32004,
        ),
        (
            Some("0.3"),
            rpc("SendMessage", message(None, create_cart_data())),
            -32009,
        ),
        (
            Some("1.0"),
            rpc("message/send", legacy_message(create_cart_data())),
            -32601,
        ),
        (
            Some("1.0"),
            rpc("NoSuchMethod", serde_json::json!({})),
            -32601,
        ),
        (
            Some("1.0"),
            rpc(
                "SendMessage",
                serde_json::json!({ "message": { "role": "ROLE_USER" } }),
            ),
            -32602,
        ),
        (
            Some("1.0"),
            serde_json::json!({ "jsonrpc": "2.0", "id": 1 }),
            -32600,
        ),
    ] {
        assert_eq!(
            rpc_error_code(&server, version, body.clone()).await,
            code,
            "{body}"
        );
    }

    let unparsable = server
        .post("/api/v1/a2a/jsonrpc")
        .add_header("a2a-version", "1.0")
        .bytes("{not json".into())
        .await;
    let body: serde_json::Value = serde_json::from_slice(unparsable.as_bytes()).unwrap();
    assert_eq!(body["error"]["code"], -32700);
}

#[tokio::test]
async fn jsonrpc_list_tasks_is_always_empty() {
    let response = jsonrpc(
        &server(),
        Some("1.0"),
        rpc("ListTasks", serde_json::json!({})),
    )
    .await;
    let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
    assert_eq!(body["result"]["tasks"], serde_json::json!([]));
}

#[tokio::test]
async fn jsonrpc_calls_are_counted_by_method_and_error_kind() {
    let server = server();
    jsonrpc(
        &server,
        Some("1.0"),
        rpc("SendMessage", message(None, create_cart_data())),
    )
    .await
    .assert_status_ok();
    jsonrpc(
        &server,
        Some("1.0"),
        rpc("GetTask", serde_json::json!({ "id": "t" })),
    )
    .await;
    let metrics = server.get("/metrics").await.text();
    assert!(
        metrics.contains(
            r#"orchestrator_operation_calls_total{operation="a2a_jsonrpc_sendmessage",status="success"}"#
        ),
        "{metrics}"
    );
    assert!(metrics.contains(
        r#"orchestrator_operation_calls_total{operation="a2a_jsonrpc_gettask",status="task_not_found"}"#
    ));
}
