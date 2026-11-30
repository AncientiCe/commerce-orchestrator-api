//! Runs the real `orchestrator-server` binary in development mode and walks the
//! README quick start: browse the demo catalog, build a cart, check out.

use serde_json::{json, Value};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

async fn start_dev_server(client: &reqwest::Client) -> Server {
    let port = free_port();
    let missing_config = std::env::temp_dir().join("orchestrator-quick-start-no-config.yaml");
    let child = Command::new(env!("CARGO_BIN_EXE_orchestrator-server"))
        .env("BIND_ADDR", format!("127.0.0.1:{port}"))
        .env("CONFIG_FILE", missing_config)
        .env_remove("ENV")
        .env_remove("DATABASE_URL")
        .env_remove("PUBLIC_BASE_URL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("orchestrator-server starts");
    let server = Server {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(res) = client
            .get(format!("{}/health/live", server.base))
            .send()
            .await
        {
            if res.status().is_success() {
                return server;
            }
        }
        assert!(
            Instant::now() < deadline,
            "dev server did not become live within 30s"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn post(client: &reqwest::Client, url: String, body: Value) -> Value {
    let res = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {url}: {e}"));
    let status = res.status();
    let text = res.text().await.expect("response body");
    assert!(status.is_success(), "POST {url} -> {status}: {text}");
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("POST {url} returned non-JSON {e}: {text}"))
}

#[tokio::test]
async fn the_dev_server_serves_a_demo_catalog_that_checks_out() {
    let client = reqwest::Client::new();
    let server = start_dev_server(&client).await;
    let api = format!("{}/api/v1", server.base);

    let found = post(
        &client,
        format!("{api}/ucp/catalog/search"),
        json!({ "query": "" }),
    )
    .await;
    let found_text = found.to_string();
    assert!(
        found_text.contains("demo-tee"),
        "the demo catalog lists demo-tee: {found_text}"
    );

    let cart = post(
        &client,
        format!("{api}/cart/commands"),
        json!({ "command": { "kind": "create_cart", "merchant_id": "demo", "currency": "USD" }, "cart_id": null }),
    )
    .await;
    let cart_id = cart["cart_id"].as_str().expect("cart_id").to_string();

    let cart = post(
        &client,
        format!("{api}/cart/commands"),
        json!({ "command": { "kind": "add_item", "item_id": "demo-tee", "quantity": 2 }, "cart_id": cart_id }),
    )
    .await;
    let total = cart["total_minor"].as_i64().expect("total_minor");
    assert!(total > 0, "the cart is priced: {cart}");

    let cart = post(
        &client,
        format!("{api}/cart/commands"),
        json!({ "command": { "kind": "start_checkout", "cart_id": cart_id, "cart_version": cart["version"] }, "cart_id": cart_id }),
    )
    .await;

    let checkout = json!({
        "tenant_id": "dev",
        "merchant_id": "demo",
        "cart_id": cart_id,
        "cart_version": cart["version"],
        "currency": "USD",
        "payment_intent": { "amount_minor": cart["total_minor"], "token_or_reference": "tok_demo" },
        "idempotency_key": "quick-start-1"
    });
    let result = post(&client, format!("{api}/checkout/execute"), checkout.clone()).await;
    let replay = post(&client, format!("{api}/checkout/execute"), checkout).await;
    assert_eq!(
        replay["transaction_id"], result["transaction_id"],
        "a repeated idempotency key returns the original checkout, not a second charge"
    );
    assert_eq!(
        result["status"], "completed",
        "checkout completes: {result}"
    );
    assert_eq!(
        result["payment_state"], "captured",
        "payment captured: {result}"
    );
    assert!(
        result["order_id"].as_str().is_some_and(|id| !id.is_empty()),
        "an order is created: {result}"
    );
}
