//! 3DS2 step-up: a checkout pauses when the payment provider asks for
//! authentication, keeps its idempotency key, and resumes once the result is
//! known, either from the provider or submitted by the agent (ACP).

use orchestrator_api::{FacadeError, OrchestratorFacade};
use orchestrator_core::contract::{
    AddItemPayload, AuthenticationOutcome, AuthenticationResult, CartCommand, CartId,
    CartProjection, CheckoutRequest, CreateCartPayload, PaymentIntent, PaymentState,
    StartCheckoutPayload, TransactionStatus,
};
use orchestrator_core::policy::PolicyEngine;
use provider_contracts::{
    AuthResult, AuthorizeOutcome, CatalogItem, PaymentError, PaymentOperationResult,
    PaymentProvider,
};
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider, MOCK_3DS_CHALLENGE_TOKEN, MOCK_3DS_DENIED_TOKEN,
    MOCK_3DS_DEVICE_DATA_TOKEN, MOCK_3DS_PENDING_TOKEN,
};
use std::sync::Arc;
use std::time::Duration;

const TENANT: &str = "tenant_1";

fn catalog() -> Arc<MockCatalogProvider> {
    let catalog = MockCatalogProvider::new();
    catalog.add_item(CatalogItem {
        id: "item_1".to_string(),
        title: "Sample Product".to_string(),
        price_minor: 1_000,
        categories: Vec::new(),
    });
    Arc::new(catalog)
}

fn facade_with(payment: Arc<dyn PaymentProvider>) -> OrchestratorFacade {
    OrchestratorFacade::new(
        catalog(),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        payment,
        Arc::new(MockReceiptProvider),
        PolicyEngine::default(),
    )
}

fn facade() -> OrchestratorFacade {
    facade_with(Arc::new(MockPaymentProvider))
}

async fn ready_cart(facade: &OrchestratorFacade) -> CartProjection {
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some(TENANT.to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let updated = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 2,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");
    facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: updated.cart_id,
                cart_version: updated.version,
            }),
            None,
        )
        .await
        .expect("start checkout")
}

fn checkout(cart: &CartProjection, token: &str, key: &str) -> CheckoutRequest {
    CheckoutRequest {
        tenant_id: TENANT.to_string(),
        merchant_id: "merchant_1".to_string(),
        cart_id: cart.cart_id,
        cart_version: cart.version,
        currency: "USD".to_string(),
        customer: None,
        location: None,
        payment_intent: PaymentIntent {
            amount_minor: cart.total_minor,
            token_or_reference: token.to_string(),
            ap2_consent_proof: None,
            payment_handler_id: Some("mock".to_string()),
            payment_method_type: None,
            mpp_method: None,
            mpp_intent: None,
        },
        idempotency_key: key.to_string(),
    }
}

fn result(outcome: AuthenticationOutcome) -> AuthenticationResult {
    AuthenticationResult {
        outcome,
        electronic_commerce_indicator: Some("05".to_string()),
        three_ds_cryptogram: Some("cavv".to_string()),
        transaction_id: Some("ds_txn_1".to_string()),
        version: Some("2.2.0".to_string()),
    }
}

async fn paused(facade: &OrchestratorFacade, token: &str, key: &str) -> CartId {
    let cart = ready_cart(facade).await;
    let outcome = facade
        .execute_checkout(checkout(&cart, token, key))
        .await
        .expect("checkout");
    assert_eq!(outcome.status, TransactionStatus::AuthenticationRequired);
    cart.cart_id
}

#[tokio::test]
async fn a_challenge_pauses_checkout_with_the_step_up_and_no_order() {
    let facade = facade();
    let before = orchestrator_observability::get_count("payment_authentication_challenges_total");
    let cart = ready_cart(&facade).await;
    let outcome = facade
        .execute_checkout(checkout(&cart, MOCK_3DS_CHALLENGE_TOKEN, "idem_pause"))
        .await
        .expect("checkout");

    assert_eq!(outcome.status, TransactionStatus::AuthenticationRequired);
    assert_eq!(outcome.payment_state, PaymentState::AuthenticationPending);
    assert!(outcome.order_id.is_none());
    let authentication = outcome.authentication.expect("step-up data");
    assert!(authentication
        .challenge_url
        .as_deref()
        .is_some_and(|url| url.starts_with("https://")));
    assert!(authentication.acquirer_details.is_some());
    assert!(
        orchestrator_observability::get_count("payment_authentication_challenges_total") > before
    );
}

#[tokio::test]
async fn device_data_collection_is_surfaced_on_its_own() {
    let facade = facade();
    let cart = ready_cart(&facade).await;
    let outcome = facade
        .execute_checkout(checkout(&cart, MOCK_3DS_DEVICE_DATA_TOKEN, "idem_ddc"))
        .await
        .expect("checkout");
    let authentication = outcome.authentication.expect("step-up data");
    assert!(authentication.device_data_collection_url.is_some());
    assert!(authentication.challenge_url.is_none());
}

#[tokio::test]
async fn retrying_the_same_key_while_waiting_returns_the_pending_action() {
    let facade = facade();
    let cart = ready_cart(&facade).await;
    let request = checkout(&cart, MOCK_3DS_PENDING_TOKEN, "idem_retry");
    let first = facade.execute_checkout(request.clone()).await.unwrap();
    let second = facade.execute_checkout(request).await.unwrap();

    assert_eq!(second.status, TransactionStatus::AuthenticationRequired);
    assert_eq!(first.transaction_id, second.transaction_id);
    assert_eq!(first.authentication, second.authentication);
}

#[tokio::test]
async fn the_provider_result_resumes_checkout_to_an_order() {
    let facade = facade();
    let cart = ready_cart(&facade).await;
    let request = checkout(&cart, MOCK_3DS_CHALLENGE_TOKEN, "idem_resume");
    facade.execute_checkout(request.clone()).await.unwrap();

    let resumed = facade
        .checkout_outcome(TENANT, &cart.cart_id)
        .await
        .unwrap()
        .expect("a 3DS checkout is on record");
    assert_eq!(resumed.status, TransactionStatus::Completed);
    assert!(resumed.order_id.is_some());
    assert!(resumed.authentication.is_none());

    // The original key now replays the final outcome, not the pause.
    let replay = facade.execute_checkout(request).await.unwrap();
    assert_eq!(replay.status, TransactionStatus::Completed);
    assert_eq!(replay.order_id, resumed.order_id);

    // Asking again does not place a second order.
    let again = facade
        .checkout_outcome(TENANT, &cart.cart_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.order_id, resumed.order_id);
}

#[tokio::test]
async fn outcomes_and_time_to_authenticate_are_recorded() {
    let facade = facade();
    let before =
        orchestrator_observability::get_count("payment_authentication_outcome_authenticated_total");
    let cart = paused(&facade, MOCK_3DS_CHALLENGE_TOKEN, "idem_metrics").await;
    facade.checkout_outcome(TENANT, &cart).await.unwrap();

    assert!(
        orchestrator_observability::get_count("payment_authentication_outcome_authenticated_total")
            > before
    );
    let rendered = orchestrator_observability::render_prometheus().unwrap();
    assert!(
        rendered.contains("operation=\"payment_authentication\""),
        "time to authenticate is observed as an operation latency"
    );
}

#[tokio::test]
async fn a_pending_authentication_stays_paused() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_PENDING_TOKEN, "idem_still").await;
    let outcome = facade
        .checkout_outcome(TENANT, &cart)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TransactionStatus::AuthenticationRequired);
    assert!(outcome.authentication.is_some());
}

#[tokio::test]
async fn a_denied_authentication_fails_the_checkout() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_DENIED_TOKEN, "idem_denied").await;
    let outcome = facade
        .checkout_outcome(TENANT, &cart)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TransactionStatus::AuthFailed);
    assert!(outcome.order_id.is_none());
}

#[tokio::test]
async fn a_submitted_result_resumes_checkout_once() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_PENDING_TOKEN, "idem_submit").await;
    let completed = facade
        .submit_authentication_result(TENANT, &cart, result(AuthenticationOutcome::Authenticated))
        .await
        .unwrap();
    assert_eq!(completed.status, TransactionStatus::Completed);
    assert!(completed.order_id.is_some());

    let repeated = facade
        .submit_authentication_result(TENANT, &cart, result(AuthenticationOutcome::Authenticated))
        .await
        .unwrap();
    assert_eq!(repeated.order_id, completed.order_id);
}

#[tokio::test]
async fn a_submitted_failure_fails_the_checkout() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_PENDING_TOKEN, "idem_submit_fail").await;
    let failed = facade
        .submit_authentication_result(TENANT, &cart, result(AuthenticationOutcome::Denied))
        .await
        .unwrap();
    assert_eq!(failed.status, TransactionStatus::AuthFailed);
}

#[tokio::test]
async fn submitting_without_a_pending_authentication_is_refused() {
    let facade = facade();
    let cart = ready_cart(&facade).await;
    let error = facade
        .submit_authentication_result(
            TENANT,
            &cart.cart_id,
            result(AuthenticationOutcome::Authenticated),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, FacadeError::NoPendingAuthentication));
}

#[tokio::test]
async fn another_tenant_can_neither_see_nor_resume_the_authentication() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_PENDING_TOKEN, "idem_tenant").await;
    assert!(facade
        .checkout_outcome("tenant_2", &cart)
        .await
        .unwrap()
        .is_none());
    let error = facade
        .submit_authentication_result(
            "tenant_2",
            &cart,
            result(AuthenticationOutcome::Authenticated),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, FacadeError::NoPendingAuthentication));
}

#[tokio::test]
async fn an_expired_authentication_times_out() {
    let facade = facade().with_payment_authentication_ttl(Duration::ZERO);
    let cart = paused(&facade, MOCK_3DS_CHALLENGE_TOKEN, "idem_expired").await;
    let outcome = facade
        .checkout_outcome(TENANT, &cart)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TransactionStatus::TimedOut);
    assert!(outcome.order_id.is_none());
}

#[tokio::test]
async fn a_cart_changed_during_authentication_is_not_charged() {
    let facade = facade();
    let cart = paused(&facade, MOCK_3DS_PENDING_TOKEN, "idem_changed").await;
    facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(cart),
        )
        .await
        .expect("add item");
    let outcome = facade
        .submit_authentication_result(TENANT, &cart, result(AuthenticationOutcome::Authenticated))
        .await
        .unwrap();
    assert_eq!(outcome.status, TransactionStatus::AuthFailed);
    assert!(outcome.order_id.is_none());
}

/// A provider that asks for 3DS2 without declaring support for it.
struct UndeclaredStepUp;

#[async_trait::async_trait]
impl PaymentProvider for UndeclaredStepUp {
    async fn authorize(&self, _: &CheckoutRequest) -> Result<AuthResult, PaymentError> {
        unreachable!("authorize_with_authentication is called instead")
    }
    async fn authorize_with_authentication(
        &self,
        request: &CheckoutRequest,
    ) -> Result<AuthorizeOutcome, PaymentError> {
        MockPaymentProvider
            .authorize_with_authentication(request)
            .await
    }
    async fn capture(
        &self,
        _: &orchestrator_core::contract::PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        unreachable!()
    }
    async fn void(
        &self,
        _: &orchestrator_core::contract::PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        unreachable!()
    }
    async fn refund(
        &self,
        _: &orchestrator_core::contract::PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        unreachable!()
    }
}

#[tokio::test]
async fn step_up_from_a_provider_that_does_not_support_it_fails_closed() {
    let facade = facade_with(Arc::new(UndeclaredStepUp));
    assert!(!facade.supports_payment_authentication());
    let cart = ready_cart(&facade).await;
    let outcome = facade
        .execute_checkout(checkout(&cart, MOCK_3DS_CHALLENGE_TOKEN, "idem_undeclared"))
        .await
        .unwrap();
    assert_eq!(outcome.status, TransactionStatus::AuthFailed);
    assert!(outcome.authentication.is_none());
}

#[tokio::test]
async fn the_mock_provider_declares_3ds_support() {
    assert!(facade().supports_payment_authentication());
}

#[tokio::test]
async fn a_pending_authentication_survives_a_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let open = || async {
        OrchestratorFacade::new_persistent(
            catalog(),
            Arc::new(MockPricingProvider),
            Arc::new(MockTaxProvider),
            Arc::new(MockGeoProvider),
            Arc::new(MockPaymentProvider),
            Arc::new(MockReceiptProvider),
            PolicyEngine::default(),
            dir.path(),
        )
        .await
        .expect("persistent facade")
    };
    let first = open().await;
    let cart = paused(&first, MOCK_3DS_PENDING_TOKEN, "idem_restart").await;
    drop(first);

    let second = open().await;
    let still = second
        .checkout_outcome(TENANT, &cart)
        .await
        .unwrap()
        .expect("record survived");
    assert_eq!(still.status, TransactionStatus::AuthenticationRequired);
    let completed = second
        .submit_authentication_result(TENANT, &cart, result(AuthenticationOutcome::Authenticated))
        .await
        .unwrap();
    assert_eq!(completed.status, TransactionStatus::Completed);
}
