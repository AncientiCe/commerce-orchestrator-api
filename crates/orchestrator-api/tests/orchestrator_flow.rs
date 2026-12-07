use orchestrator_api::OrchestratorFacade;
use orchestrator_core::contract::{
    AddItemPayload, ApplyAdjustmentPayload, CartCommand, CheckoutRequest, CreateCartPayload,
    PaymentIntent, PaymentLifecycleRequest, SetFulfillmentSelectionPayload, StartCheckoutPayload,
    TransactionStatus,
};
use orchestrator_core::fulfillment::{
    FulfillmentDestination, FulfillmentMethodType, PostalAddress,
};
use orchestrator_core::policy::PolicyEngine;
use provider_contracts::CatalogItem;
use provider_mocks::{
    MockCatalogProvider, MockGeoProvider, MockPaymentProvider, MockPricingProvider,
    MockReceiptProvider, MockTaxProvider,
};
use std::sync::Arc;

fn build_facade() -> OrchestratorFacade {
    let catalog = MockCatalogProvider::new();
    catalog.add_item(CatalogItem {
        id: "item_1".to_string(),
        title: "Sample Product".to_string(),
        price_minor: 1_000,
        categories: Vec::new(),
    });
    OrchestratorFacade::new(
        Arc::new(catalog),
        Arc::new(MockPricingProvider),
        Arc::new(MockTaxProvider),
        Arc::new(MockGeoProvider),
        Arc::new(MockPaymentProvider),
        Arc::new(MockReceiptProvider),
        PolicyEngine::default(),
    )
}

#[tokio::test]
async fn completes_happy_path_transaction() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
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
    let ready = facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: updated.cart_id,
                cart_version: updated.version,
            }),
            None,
        )
        .await
        .expect("start checkout");

    let result = facade
        .execute_checkout(CheckoutRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            cart_id: ready.cart_id,
            cart_version: ready.version,
            currency: "USD".to_string(),
            customer: None,
            location: None,
            payment_intent: PaymentIntent {
                amount_minor: ready.total_minor,
                token_or_reference: "tok_x".to_string(),
                ap2_consent_proof: Some("proof_1".to_string()),
                payment_handler_id: Some("mock".to_string()),
                payment_method_type: None,
                mpp_method: None,
                mpp_intent: None,
            },
            idempotency_key: "idem_happy".to_string(),
        })
        .await
        .expect("execute checkout");

    assert_eq!(result.status, TransactionStatus::Completed);
    assert!(result.receipt_payload.is_some());
    let captured = facade
        .capture_payment(&PaymentLifecycleRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            transaction_id: result.transaction_id.clone(),
            amount_minor: result.totals_breakdown.total_minor,
            idempotency_key: "cap_1".to_string(),
        })
        .await
        .expect("capture payment");
    assert!(captured.success);
}

#[tokio::test]
async fn idempotency_returns_same_terminal_outcome() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: created.cart_id,
                cart_version: created.version,
            }),
            None,
        )
        .await
        .expect("start checkout");
    let req = CheckoutRequest {
        tenant_id: "tenant_1".to_string(),
        merchant_id: "merchant_1".to_string(),
        cart_id: ready.cart_id,
        cart_version: ready.version,
        currency: "USD".to_string(),
        customer: None,
        location: None,
        payment_intent: PaymentIntent {
            amount_minor: ready.total_minor,
            token_or_reference: "tok_x".to_string(),
            ap2_consent_proof: Some("proof_2".to_string()),
            payment_handler_id: Some("mock".to_string()),
            payment_method_type: None,
            mpp_method: None,
            mpp_intent: None,
        },
        idempotency_key: "idem_same".to_string(),
    };

    let first = facade
        .execute_checkout(req.clone())
        .await
        .expect("first execute");
    let second = facade.execute_checkout(req).await.expect("second execute");

    assert_eq!(first.transaction_id, second.transaction_id);
    assert_eq!(first.status, second.status);
}

#[tokio::test]
async fn capture_payment_idempotent_under_same_key() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: ready.cart_id,
                cart_version: ready.version,
            }),
            None,
        )
        .await
        .expect("start checkout");
    let result = facade
        .execute_checkout(CheckoutRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            cart_id: ready.cart_id,
            cart_version: ready.version,
            currency: "USD".to_string(),
            customer: None,
            location: None,
            payment_intent: PaymentIntent {
                amount_minor: ready.total_minor,
                token_or_reference: "tok".to_string(),
                ap2_consent_proof: None,
                payment_handler_id: None,
                payment_method_type: None,
                mpp_method: None,
                mpp_intent: None,
            },
            idempotency_key: "idem_cap".to_string(),
        })
        .await
        .expect("checkout");
    let req = PaymentLifecycleRequest {
        tenant_id: "tenant_1".to_string(),
        merchant_id: "merchant_1".to_string(),
        transaction_id: result.transaction_id.clone(),
        amount_minor: result.totals_breakdown.total_minor,
        idempotency_key: "cap_idem_key".to_string(),
    };
    let first = facade.capture_payment(&req).await.expect("first capture");
    let second = facade.capture_payment(&req).await.expect("second capture");
    assert!(first.success);
    assert!(second.success);
}

#[tokio::test]
async fn run_reconciliation_returns_no_mismatch_when_in_sync() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: ready.cart_id,
                cart_version: ready.version,
            }),
            None,
        )
        .await
        .expect("start checkout");
    let result = facade
        .execute_checkout(CheckoutRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            cart_id: ready.cart_id,
            cart_version: ready.version,
            currency: "USD".to_string(),
            customer: None,
            location: None,
            payment_intent: PaymentIntent {
                amount_minor: ready.total_minor,
                token_or_reference: "tok".to_string(),
                ap2_consent_proof: None,
                payment_handler_id: None,
                payment_method_type: None,
                mpp_method: None,
                mpp_intent: None,
            },
            idempotency_key: "idem_recon".to_string(),
        })
        .await
        .expect("checkout");
    let report = facade
        .run_reconciliation(std::slice::from_ref(&result.transaction_id))
        .await;
    assert!(
        report.mismatches.is_empty(),
        "no drift when provider has no state"
    );
}

#[tokio::test]
async fn accept_incoming_event_once_dedupes_duplicate_delivery() {
    let facade = build_facade();
    let first = facade
        .accept_incoming_event_once("webhook_evt_1")
        .await
        .expect("accept once");
    let second = facade
        .accept_incoming_event_once("webhook_evt_1")
        .await
        .expect("accept once");
    assert!(first, "first delivery accepted");
    assert!(
        !second,
        "duplicate delivery must be rejected for at-least-once idempotent handling"
    );
}

#[tokio::test]
async fn dead_letter_replay_roundtrip() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");
    let ready = facade
        .dispatch_cart_command(
            CartCommand::StartCheckout(StartCheckoutPayload {
                cart_id: ready.cart_id,
                cart_version: ready.version,
            }),
            None,
        )
        .await
        .expect("start checkout");
    let _ = facade
        .execute_checkout(CheckoutRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            cart_id: ready.cart_id,
            cart_version: ready.version,
            currency: "USD".to_string(),
            customer: None,
            location: None,
            payment_intent: PaymentIntent {
                amount_minor: ready.total_minor,
                token_or_reference: "tok".to_string(),
                ap2_consent_proof: None,
                payment_handler_id: None,
                payment_method_type: None,
                mpp_method: None,
                mpp_intent: None,
            },
            idempotency_key: "idem_dl".to_string(),
        })
        .await
        .expect("checkout");
    for _ in 0..4 {
        facade.process_outbox_once(3).await.expect("process outbox");
    }
    let dl = facade.list_dead_letter().await;
    assert_eq!(
        dl.len(),
        1,
        "one message in dead-letter after 4 process attempts"
    );
    let msg_id = dl[0].id.clone();
    let replayed = facade
        .replay_from_dead_letter(&msg_id)
        .await
        .expect("replay");
    assert!(replayed);
    let dl_after = facade.list_dead_letter().await;
    assert!(dl_after.is_empty(), "replay removes from dead-letter");
}

#[tokio::test]
async fn apply_adjustment_reprices_and_updates_cart_version() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let with_item = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");
    let adjusted = facade
        .dispatch_cart_command(
            CartCommand::ApplyAdjustment(ApplyAdjustmentPayload {
                code: "order:promo10".to_string(),
            }),
            Some(with_item.cart_id),
        )
        .await
        .expect("apply adjustment");
    assert_eq!(adjusted.version, with_item.version + 1);
    assert!(adjusted.total_minor >= 0);
}

#[tokio::test]
async fn set_fulfillment_selection_quotes_and_selects_shipping_option() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let with_item = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");

    let quoted = facade
        .dispatch_cart_command(
            CartCommand::SetFulfillmentSelection(Box::new(SetFulfillmentSelectionPayload {
                method_type: FulfillmentMethodType::Shipping,
                line_item_ids: Vec::new(),
                destination: FulfillmentDestination::Shipping {
                    id: "dest_1".to_string(),
                    address: PostalAddress {
                        street_address: Some("1 Market St".to_string()),
                        address_locality: Some("San Francisco".to_string()),
                        address_region: Some("CA".to_string()),
                        address_country: Some("US".to_string()),
                        postal_code: Some("94105".to_string()),
                        ..Default::default()
                    },
                },
                selected_option_id: None,
            })),
            Some(with_item.cart_id),
        )
        .await
        .expect("quote fulfillment");
    let fulfillment = quoted.fulfillment.as_ref().expect("fulfillment state");
    assert_eq!(fulfillment.methods.len(), 1);
    let method = &fulfillment.methods[0];
    assert_eq!(method.method_type, FulfillmentMethodType::Shipping);
    let group = &method.groups[0];
    assert_eq!(group.options.len(), 2);
    assert_eq!(group.selected_option_id, None);
    assert_eq!(quoted.fulfillment_minor, 0);
    assert_eq!(quoted.total_minor, with_item.total_minor);

    let selected = facade
        .dispatch_cart_command(
            CartCommand::SetFulfillmentSelection(Box::new(SetFulfillmentSelectionPayload {
                method_type: FulfillmentMethodType::Shipping,
                line_item_ids: Vec::new(),
                destination: FulfillmentDestination::Shipping {
                    id: "dest_1".to_string(),
                    address: PostalAddress::default(),
                },
                selected_option_id: Some("express".to_string()),
            })),
            Some(with_item.cart_id),
        )
        .await
        .expect("select fulfillment option");
    assert_eq!(selected.fulfillment_minor, 1_000);
    assert_eq!(
        selected.total_minor,
        with_item.total_minor + 1_000,
        "total must include the selected fulfillment option amount"
    );
    let selected_method = &selected.fulfillment.as_ref().unwrap().methods[0];
    assert_eq!(
        selected_method.groups[0].selected_option_id.as_deref(),
        Some("express")
    );
}

#[tokio::test]
async fn set_fulfillment_selection_rejects_unknown_option() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let with_item = facade
        .dispatch_cart_command(
            CartCommand::AddItem(AddItemPayload {
                item_id: "item_1".to_string(),
                quantity: 1,
            }),
            Some(created.cart_id),
        )
        .await
        .expect("add item");

    let err = facade
        .dispatch_cart_command(
            CartCommand::SetFulfillmentSelection(Box::new(SetFulfillmentSelectionPayload {
                method_type: FulfillmentMethodType::Shipping,
                line_item_ids: Vec::new(),
                destination: FulfillmentDestination::Shipping {
                    id: "dest_1".to_string(),
                    address: PostalAddress::default(),
                },
                selected_option_id: Some("does-not-exist".to_string()),
            })),
            Some(with_item.cart_id),
        )
        .await
        .expect_err("unknown fulfillment option must fail");
    assert!(format!("{}", err).contains("fulfillment"));
}

#[tokio::test]
async fn apply_item_adjustment_rejects_unknown_item() {
    let facade = build_facade();
    let created = facade
        .dispatch_cart_command(
            CartCommand::CreateCart(CreateCartPayload {
                merchant_id: "merchant_1".to_string(),
                currency: "USD".to_string(),
                tenant_id: Some("tenant_1".to_string()),
            }),
            None,
        )
        .await
        .expect("create cart");
    let err = facade
        .dispatch_cart_command(
            CartCommand::ApplyAdjustment(ApplyAdjustmentPayload {
                code: "item:does-not-exist:promo".to_string(),
            }),
            Some(created.cart_id),
        )
        .await
        .expect_err("unknown item-level adjustment must fail");
    assert!(format!("{}", err).contains("catalog"));
}
