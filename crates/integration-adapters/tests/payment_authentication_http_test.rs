//! The HTTP payment adapter's 3DS2 step-up wire contract.

use integration_adapters::{ClientConfig, PaymentHttpAdapter};
use orchestrator_core::contract::{
    AuthenticationOutcome, AuthenticationResult, CartId, CheckoutRequest, PaymentIntent,
};
use provider_contracts::{AuthenticationStatus, AuthorizeOutcome, PaymentProvider};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> CheckoutRequest {
    CheckoutRequest {
        tenant_id: "t1".to_string(),
        merchant_id: "m1".to_string(),
        cart_id: CartId::new(),
        cart_version: 1,
        currency: "USD".to_string(),
        customer: None,
        location: None,
        payment_intent: PaymentIntent {
            amount_minor: 1000,
            token_or_reference: "tok".to_string(),
            ap2_consent_proof: None,
            payment_handler_id: None,
            payment_method_type: None,
            mpp_method: None,
            mpp_intent: None,
        },
        idempotency_key: "key-3ds".to_string(),
    }
}

fn adapter(server: &MockServer) -> PaymentHttpAdapter {
    PaymentHttpAdapter::new(server.uri(), ClientConfig::default())
        .unwrap()
        .with_authentication(true)
}

#[tokio::test]
async fn authentication_is_off_unless_configured() {
    let server = MockServer::start().await;
    let plain = PaymentHttpAdapter::new(server.uri(), ClientConfig::default()).unwrap();
    assert!(!plain.supports_authentication());
    assert!(adapter(&server).supports_authentication());
}

#[tokio::test]
async fn an_authentication_required_answer_becomes_a_step_up() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/authorize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "authorized": false,
            "reference": "pay_ref_1",
            "authentication_required": {
                "authentication_id": "auth_1",
                "challenge_url": "https://psp.example/3ds/challenge/auth_1",
                "acquirer_details": {
                    "acquirer_bin": "411111",
                    "acquirer_country": "US",
                    "acquirer_merchant_id": "acq_m1",
                    "merchant_name": "Example"
                },
                "directory_server": "visa"
            }
        })))
        .mount(&server)
        .await;

    let outcome = adapter(&server)
        .authorize_with_authentication(&request())
        .await
        .unwrap();
    let AuthorizeOutcome::AuthenticationRequired(authentication) = outcome else {
        panic!("expected a step-up, got {outcome:?}");
    };
    assert_eq!(authentication.authentication_id, "auth_1");
    assert_eq!(
        authentication.challenge_url.as_deref(),
        Some("https://psp.example/3ds/challenge/auth_1")
    );
    assert!(authentication.device_data_collection_url.is_none());
    assert_eq!(authentication.directory_server.as_deref(), Some("visa"));
    assert_eq!(
        authentication
            .acquirer_details
            .unwrap()
            .acquirer_merchant_id,
        "acq_m1"
    );
}

#[tokio::test]
async fn a_plain_answer_is_an_ordinary_authorization() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/authorize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "authorized": true,
            "reference": "pay_ref_1"
        })))
        .mount(&server)
        .await;

    let outcome = adapter(&server)
        .authorize_with_authentication(&request())
        .await
        .unwrap();
    assert!(matches!(outcome, AuthorizeOutcome::Completed(auth) if auth.authorized));
}

#[tokio::test]
async fn authentication_status_reads_pending_and_completed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/authentication/auth_pending"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": "pending" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/authentication/auth_done"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "completed",
            "result": {
                "outcome": "authenticated",
                "electronic_commerce_indicator": "05",
                "three_ds_cryptogram": "cavv",
                "transaction_id": "ds_1",
                "version": "2.2.0"
            }
        })))
        .mount(&server)
        .await;

    let adapter = adapter(&server);
    assert!(matches!(
        adapter.authentication_status("auth_pending").await.unwrap(),
        AuthenticationStatus::Pending
    ));
    let AuthenticationStatus::Completed(result) =
        adapter.authentication_status("auth_done").await.unwrap()
    else {
        panic!("expected a finished authentication");
    };
    assert_eq!(result.outcome, AuthenticationOutcome::Authenticated);
    assert_eq!(result.three_ds_cryptogram.as_deref(), Some("cavv"));
}

#[tokio::test]
async fn an_unknown_status_is_an_error_not_a_guess() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/authentication/auth_odd"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": "completed" })),
        )
        .mount(&server)
        .await;
    assert!(adapter(&server)
        .authentication_status("auth_odd")
        .await
        .is_err());
}

#[tokio::test]
async fn authorize_authenticated_sends_the_checkout_and_the_result_idempotently() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/authentication/auth_1/authorize"))
        .and(header("Idempotency-Key", "key-3ds:authenticated"))
        .and(body_partial_json(serde_json::json!({
            "checkout": { "idempotency_key": "key-3ds" },
            "result": { "outcome": "authenticated", "three_ds_cryptogram": "cavv" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "authorized": true,
            "reference": "pay_ref_3ds"
        })))
        .mount(&server)
        .await;

    let auth = adapter(&server)
        .authorize_authenticated(
            &request(),
            "auth_1",
            &AuthenticationResult {
                outcome: AuthenticationOutcome::Authenticated,
                electronic_commerce_indicator: Some("05".to_string()),
                three_ds_cryptogram: Some("cavv".to_string()),
                transaction_id: Some("ds_1".to_string()),
                version: Some("2.2.0".to_string()),
            },
        )
        .await
        .unwrap();
    assert!(auth.authorized);
    assert_eq!(auth.reference, "pay_ref_3ds");
}
