//! Orchestration runner: cart lifecycle + checkout execution.

use crate::authentication::{
    CheckoutAuthenticationRecord, CheckoutAuthenticationStore, InMemoryCheckoutAuthenticationStore,
};
use crate::commit::InMemoryCommitStore;
use crate::effects::{DeadLetter, InMemoryMandateDedupeStore, InboxDedupe, Outbox, OutboxMessage};
use crate::events::CartStreamEvent;
use crate::idempotency::{IdempotencyKey, IdempotencyState, InMemoryIdempotencyStore};
use crate::inventory::InMemoryReservationStore;
use crate::order::InMemoryOrderStore;
use crate::payment_state::{
    InMemoryPaymentStateStore, PaymentMismatch, PaymentStateStore, ReconciliationReport,
};
use crate::persistence;
use crate::replay::{InMemoryResponseReplayStore, ResponseReplayStore};
use crate::store_error::StoreError;
use crate::store_traits::{OutboxDeliverer, *};
use crate::webhooks::{InMemoryWebhookStore, WebhookRegistration, WebhookStore};
use orchestrator_core::contract::{PaymentState, *};
use orchestrator_core::policy::{PolicyCheckResult, PolicyEngine};
use orchestrator_core::state_machine::{
    next_cart_state, next_checkout_state, paused_status, terminal_status, CartEvent, CartState,
    CheckoutEvent, CheckoutState,
};
use orchestrator_core::validation::{validate_cart_command, validate_checkout_request};
use provider_contracts::{
    AuthResult, AuthenticationStatus, AuthorizeOutcome, CatalogProvider, FulfillmentProvider,
    FulfillmentQuoteRequest, GeoProvider, PaymentOperationResult, PaymentProvider, PricingProvider,
    ReceiptProvider, TaxProvider,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::Duration;
use uuid::Uuid;

#[derive(Clone, Default)]
pub struct InMemoryEventStore {
    cart_events: Arc<Mutex<HashMap<CartId, Vec<CartStreamEvent>>>>,
    cart_snapshots: Arc<Mutex<HashMap<CartId, CartProjection>>>,
    cart_states: Arc<Mutex<HashMap<CartId, CartState>>>,
}

impl InMemoryEventStore {
    pub async fn append_cart_event(&self, cart_id: CartId, event: CartStreamEvent) {
        let mut guard = self.cart_events.lock().await;
        guard.entry(cart_id).or_default().push(event);
    }

    pub async fn put_cart_snapshot(&self, snapshot: CartProjection) {
        self.cart_snapshots
            .lock()
            .await
            .insert(snapshot.cart_id, snapshot);
    }

    pub async fn get_cart_snapshot(&self, cart_id: &CartId) -> Option<CartProjection> {
        self.cart_snapshots.lock().await.get(cart_id).cloned()
    }

    pub async fn get_cart_state(&self, cart_id: &CartId) -> Option<CartState> {
        self.cart_states.lock().await.get(cart_id).copied()
    }

    pub async fn set_cart_state(&self, cart_id: CartId, state: CartState) {
        self.cart_states.lock().await.insert(cart_id, state);
    }
}

#[async_trait::async_trait]
impl EventStore for InMemoryEventStore {
    async fn append_cart_event(
        &self,
        cart_id: CartId,
        event: CartStreamEvent,
    ) -> Result<(), StoreError> {
        let mut guard = self.cart_events.lock().await;
        guard.entry(cart_id).or_default().push(event);
        Ok(())
    }
    async fn put_cart_snapshot(&self, snapshot: CartProjection) -> Result<(), StoreError> {
        self.cart_snapshots
            .lock()
            .await
            .insert(snapshot.cart_id, snapshot);
        Ok(())
    }
    async fn get_cart_snapshot(&self, cart_id: &CartId) -> Option<CartProjection> {
        self.cart_snapshots.lock().await.get(cart_id).cloned()
    }
    async fn get_cart_state(&self, cart_id: &CartId) -> Option<CartState> {
        self.cart_states.lock().await.get(cart_id).copied()
    }
    async fn set_cart_state(&self, cart_id: CartId, state: CartState) -> Result<(), StoreError> {
        self.cart_states.lock().await.insert(cart_id, state);
        Ok(())
    }
}

#[derive(Clone)]
pub struct ProviderSet {
    pub catalog: Arc<dyn CatalogProvider>,
    pub pricing: Arc<dyn PricingProvider>,
    pub tax: Arc<dyn TaxProvider>,
    pub geo: Arc<dyn GeoProvider>,
    pub payment: Arc<dyn PaymentProvider>,
    pub receipt: Arc<dyn ReceiptProvider>,
    /// Rating provider for shipping and pickup. When absent the built-in static
    /// rate table is used, which is only suitable for development.
    pub fulfillment: Option<Arc<dyn FulfillmentProvider>>,
}

#[derive(Clone)]
pub struct Runner {
    providers: ProviderSet,
    event_store: Arc<dyn EventStore>,
    idempotency: Arc<dyn IdempotencyStore>,
    commit_store: Arc<dyn CommitStore>,
    reservation_store: Arc<dyn ReservationStore>,
    outbox: Arc<dyn OutboxStore>,
    inbox: Arc<dyn InboxStore>,
    dead_letter: Arc<dyn DeadLetterStore>,
    order_store: Arc<dyn OrderStore>,
    payment_state_store: Arc<dyn PaymentStateStore>,
    mandate_dedupe_store: Arc<dyn MandateDedupeStore>,
    webhook_store: Arc<dyn WebhookStore>,
    authentication_store: Arc<dyn CheckoutAuthenticationStore>,
    /// Stored responses for `Idempotency-Key` replay at the API edge.
    response_replay: Arc<dyn ResponseReplayStore>,
    /// How long a checkout may wait on 3DS2 authentication before it times out.
    authentication_ttl: Duration,
    policy: PolicyEngine,
    outbox_deliverer: Option<Arc<dyn OutboxDeliverer>>,
}

/// Default time a buyer has to finish 3DS2 authentication.
pub const DEFAULT_AUTHENTICATION_TTL: Duration = Duration::from_secs(15 * 60);

impl Runner {
    /// Create a runner with in-memory stores (for tests and development).
    pub fn new(providers: ProviderSet, policy: PolicyEngine) -> Self {
        Self::with_stores(
            providers,
            policy,
            Arc::new(InMemoryEventStore::default()),
            Arc::new(InMemoryIdempotencyStore::default()),
            Arc::new(InMemoryCommitStore::default()),
            Arc::new(InMemoryReservationStore::default()),
            Arc::new(Outbox::default()),
            Arc::new(InboxDedupe::default()),
            Arc::new(DeadLetter::default()),
            Arc::new(InMemoryOrderStore::default()),
            Arc::new(InMemoryPaymentStateStore::default()),
            Arc::new(InMemoryMandateDedupeStore::default()),
            Arc::new(InMemoryWebhookStore::default()),
            Arc::new(InMemoryCheckoutAuthenticationStore::default()),
            Arc::new(InMemoryResponseReplayStore::default()),
            None,
        )
    }

    /// Change how long a checkout may wait on 3DS2 authentication.
    pub fn with_authentication_ttl(mut self, ttl: Duration) -> Self {
        self.authentication_ttl = ttl;
        self
    }

    /// Route fulfillment rating to a provider instead of the built-in static rate table.
    pub fn with_fulfillment_provider(mut self, provider: Arc<dyn FulfillmentProvider>) -> Self {
        self.providers.fulfillment = Some(provider);
        self
    }

    /// Create a runner with persistent file-backed stores (for production).
    pub async fn new_persistent(
        providers: ProviderSet,
        policy: PolicyEngine,
        base_path: impl AsRef<std::path::Path>,
    ) -> Result<Self, std::io::Error> {
        let stores = persistence::open_persistent_stores(base_path).await?;
        Ok(Self {
            providers,
            event_store: stores.event_store(),
            idempotency: stores.idempotency(),
            commit_store: stores.commit_store(),
            reservation_store: stores.reservation_store(),
            outbox: stores.outbox(),
            inbox: stores.inbox(),
            dead_letter: stores.dead_letter(),
            order_store: stores.order_store(),
            payment_state_store: stores.payment_state_store(),
            mandate_dedupe_store: stores.mandate_dedupe_store(),
            webhook_store: stores.webhook_store(),
            authentication_store: stores.authentication_store(),
            response_replay: stores.response_replay(),
            authentication_ttl: DEFAULT_AUTHENTICATION_TTL,
            policy,
            outbox_deliverer: None,
        })
    }

    /// Create a runner with persistent PostgreSQL-backed stores.
    pub async fn new_postgres(
        providers: ProviderSet,
        policy: PolicyEngine,
        database_url: &str,
    ) -> Result<Self, std::io::Error> {
        let stores = persistence::open_postgres_stores(database_url).await?;
        Ok(Self {
            providers,
            event_store: stores.event_store(),
            idempotency: stores.idempotency(),
            commit_store: stores.commit_store(),
            reservation_store: stores.reservation_store(),
            outbox: stores.outbox(),
            inbox: stores.inbox(),
            dead_letter: stores.dead_letter(),
            order_store: stores.order_store(),
            payment_state_store: stores.payment_state_store(),
            mandate_dedupe_store: stores.mandate_dedupe_store(),
            webhook_store: stores.webhook_store(),
            authentication_store: stores.authentication_store(),
            response_replay: stores.response_replay(),
            authentication_ttl: DEFAULT_AUTHENTICATION_TTL,
            policy,
            outbox_deliverer: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn with_stores(
        providers: ProviderSet,
        policy: PolicyEngine,
        event_store: Arc<dyn EventStore>,
        idempotency: Arc<dyn IdempotencyStore>,
        commit_store: Arc<dyn CommitStore>,
        reservation_store: Arc<dyn ReservationStore>,
        outbox: Arc<dyn OutboxStore>,
        inbox: Arc<dyn InboxStore>,
        dead_letter: Arc<dyn DeadLetterStore>,
        order_store: Arc<dyn OrderStore>,
        payment_state_store: Arc<dyn PaymentStateStore>,
        mandate_dedupe_store: Arc<dyn MandateDedupeStore>,
        webhook_store: Arc<dyn WebhookStore>,
        authentication_store: Arc<dyn CheckoutAuthenticationStore>,
        response_replay: Arc<dyn ResponseReplayStore>,
        outbox_deliverer: Option<Arc<dyn OutboxDeliverer>>,
    ) -> Self {
        Self {
            providers,
            event_store,
            idempotency,
            commit_store,
            reservation_store,
            outbox,
            inbox,
            dead_letter,
            order_store,
            payment_state_store,
            mandate_dedupe_store,
            webhook_store,
            authentication_store,
            response_replay,
            authentication_ttl: DEFAULT_AUTHENTICATION_TTL,
            policy,
            outbox_deliverer,
        }
    }

    /// The store that keeps responses for `Idempotency-Key` replay.
    pub fn response_replay(&self) -> Arc<dyn ResponseReplayStore> {
        Arc::clone(&self.response_replay)
    }

    pub async fn dispatch_cart_command(
        &self,
        command: CartCommand,
        cart_id: Option<CartId>,
    ) -> Result<CartProjection, RunnerError> {
        let validation = validate_cart_command(&command);
        if !validation.valid {
            return Err(RunnerError::Validation(validation.errors));
        }
        if let Some(target) = mutated_cart(&command, cart_id) {
            if let Some(cart) = self.event_store.get_cart_snapshot(&target).await {
                ensure_open(&cart)?;
            }
        }

        match command {
            CartCommand::CreateCart(payload) => {
                let id = CartId::new();
                let projection = CartProjection {
                    cart_id: id,
                    version: 1,
                    currency: payload.currency.clone(),
                    merchant_id: payload.merchant_id.clone(),
                    tenant_id: payload.tenant_id.clone(),
                    lines: Vec::new(),
                    subtotal_minor: 0,
                    tax_minor: 0,
                    total_minor: 0,
                    geo_ok: true,
                    status: CartStatus::Draft,
                    fulfillment: None,
                    fulfillment_minor: 0,
                    adjustment_codes: Vec::new(),
                    discounts: Vec::new(),
                    discount_minor: 0,
                    order_id: None,
                };
                self.event_store
                    .append_cart_event(
                        id,
                        CartStreamEvent::Created {
                            merchant_id: payload.merchant_id,
                            currency: payload.currency,
                        },
                    )
                    .await?;
                self.event_store
                    .put_cart_snapshot(projection.clone())
                    .await?;
                self.event_store
                    .set_cart_state(id, CartState::CartCreated)
                    .await?;
                Ok(projection)
            }
            CartCommand::AddItem(payload) => {
                let id = cart_id.ok_or(RunnerError::MissingCartId)?;
                let item = self
                    .providers
                    .catalog
                    .get_item(&payload.item_id)
                    .await
                    .map_err(catalog_error)?;
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                let line_id = format!("li_{}", Uuid::new_v4());
                let line = CartLineProjection {
                    line_id: line_id.clone(),
                    item_id: item.id,
                    title: item.title,
                    quantity: payload.quantity,
                    unit_price_minor: item.price_minor,
                    total_minor: item.price_minor * i64::from(payload.quantity),
                };
                projection.lines.push(line);
                projection.version += 1;
                self.mutate_and_recalculate(
                    id,
                    projection,
                    CartStreamEvent::ItemAdded {
                        line_id,
                        item_id: payload.item_id,
                        quantity: payload.quantity,
                    },
                )
                .await
            }
            CartCommand::UpdateItemQty(payload) => {
                let id = cart_id.ok_or(RunnerError::MissingCartId)?;
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                let line = projection
                    .lines
                    .iter_mut()
                    .find(|l| l.line_id == payload.line_id)
                    .ok_or(RunnerError::LineNotFound)?;
                line.quantity = payload.quantity;
                line.total_minor = line.unit_price_minor * i64::from(line.quantity);
                projection.version += 1;
                self.mutate_and_recalculate(
                    id,
                    projection,
                    CartStreamEvent::ItemQtyUpdated {
                        line_id: payload.line_id,
                        quantity: payload.quantity,
                    },
                )
                .await
            }
            CartCommand::RemoveItem(payload) => {
                let id = cart_id.ok_or(RunnerError::MissingCartId)?;
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                projection
                    .lines
                    .retain(|line| line.line_id != payload.line_id);
                projection.version += 1;
                self.mutate_and_recalculate(
                    id,
                    projection,
                    CartStreamEvent::ItemRemoved {
                        line_id: payload.line_id,
                    },
                )
                .await
            }
            CartCommand::ApplyAdjustment(payload) => {
                let id = cart_id.ok_or(RunnerError::MissingCartId)?;
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                self.validate_adjustment(&payload.code).await?;
                if !projection.adjustment_codes.contains(&payload.code) {
                    projection.adjustment_codes.push(payload.code.clone());
                }
                projection.version += 1;
                self.mutate_and_recalculate(
                    id,
                    projection,
                    CartStreamEvent::AdjustmentApplied { code: payload.code },
                )
                .await
            }
            CartCommand::SetFulfillmentSelection(payload) => {
                let id = cart_id.ok_or(RunnerError::MissingCartId)?;
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                let line_item_ids = if payload.line_item_ids.is_empty() {
                    projection
                        .lines
                        .iter()
                        .map(|l| l.line_id.clone())
                        .collect::<Vec<_>>()
                } else {
                    for line_id in &payload.line_item_ids {
                        if !projection.lines.iter().any(|l| &l.line_id == line_id) {
                            return Err(RunnerError::LineNotFound);
                        }
                    }
                    payload.line_item_ids.clone()
                };

                let options = match self.providers.fulfillment.as_ref() {
                    Some(provider) => {
                        let quote = FulfillmentQuoteRequest {
                            method_type: payload.method_type,
                            destination: payload.destination.clone(),
                            line_item_ids: line_item_ids.clone(),
                        };
                        let started = std::time::Instant::now();
                        let result = provider.quote_options(&projection, &quote).await;
                        orchestrator_observability::observe_operation(
                            "fulfillment_quote",
                            if result.is_ok() { "success" } else { "error" },
                            started.elapsed().as_secs_f64(),
                        );
                        result.map_err(|e| RunnerError::FulfillmentQuote(e.to_string()))?
                    }
                    None => orchestrator_core::fulfillment::default_options_for_method(
                        payload.method_type,
                    ),
                };
                if let Some(selected) = payload.selected_option_id.as_ref() {
                    if !options.iter().any(|o| &o.id == selected) {
                        return Err(RunnerError::FulfillmentOptionNotFound);
                    }
                }
                let selected_amount = payload
                    .selected_option_id
                    .as_ref()
                    .and_then(|selected| options.iter().find(|o| &o.id == selected))
                    .map(|o| o.amount_minor)
                    .unwrap_or(0);

                let group = orchestrator_core::fulfillment::FulfillmentGroup {
                    id: format!("fg_{}", Uuid::new_v4()),
                    line_item_ids: line_item_ids.clone(),
                    options,
                    selected_option_id: payload.selected_option_id.clone(),
                };
                let method = orchestrator_core::fulfillment::FulfillmentMethod {
                    id: format!("fm_{}", Uuid::new_v4()),
                    method_type: payload.method_type,
                    line_item_ids,
                    selected_destination_id: Some(payload.destination.id().to_string()),
                    destinations: vec![payload.destination.clone()],
                    groups: vec![group],
                };

                let mut state = projection.fulfillment.take().unwrap_or_default();
                state
                    .methods
                    .retain(|m| m.method_type != payload.method_type);
                state.methods.push(method);
                projection.fulfillment = Some(state);
                projection.fulfillment_minor = selected_amount;
                self.apply_discounts(&mut projection).await?;
                // The destination just changed, so the geo verdict on this cart is stale.
                projection.geo_ok = self.check_geo(&projection).await?;
                projection.version += 1;

                self.event_store
                    .append_cart_event(
                        id,
                        CartStreamEvent::FulfillmentSelected {
                            method_type: payload.method_type,
                            selected_option_id: payload.selected_option_id.clone(),
                            amount_minor: selected_amount,
                        },
                    )
                    .await?;
                self.event_store
                    .put_cart_snapshot(projection.clone())
                    .await?;
                orchestrator_observability::incr("cart_fulfillment_selection_total");
                Ok(projection)
            }
            CartCommand::GetCart(payload) => self
                .event_store
                .get_cart_snapshot(&payload.cart_id)
                .await
                .ok_or(RunnerError::CartNotFound),
            CartCommand::StartCheckout(payload) => {
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&payload.cart_id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                if projection.version != payload.cart_version {
                    return Err(RunnerError::CartVersionConflict {
                        expected: payload.cart_version,
                        current: projection.version,
                    });
                }
                projection.status = CartStatus::CheckoutReady;
                projection.version += 1;
                self.event_store
                    .append_cart_event(payload.cart_id, CartStreamEvent::CheckoutReady)
                    .await?;
                self.event_store
                    .put_cart_snapshot(projection.clone())
                    .await?;
                self.transition_cart(payload.cart_id, CartEvent::MarkCheckoutReady)
                    .await?;
                Ok(projection)
            }
            CartCommand::CancelCart(payload) => {
                let mut projection = self
                    .event_store
                    .get_cart_snapshot(&payload.cart_id)
                    .await
                    .ok_or(RunnerError::CartNotFound)?;
                projection.status = CartStatus::Cancelled;
                projection.version += 1;
                self.event_store
                    .append_cart_event(payload.cart_id, CartStreamEvent::Cancelled)
                    .await?;
                self.event_store
                    .put_cart_snapshot(projection.clone())
                    .await?;
                self.transition_cart(payload.cart_id, CartEvent::Cancel)
                    .await?;
                Ok(projection)
            }
            _ => Err(RunnerError::UnsupportedCommand),
        }
    }

    pub async fn execute_checkout(
        &self,
        request: CheckoutRequest,
    ) -> Result<TransactionResult, RunnerError> {
        self.execute_checkout_for_instrument(request, None).await
    }

    /// [`Self::execute_checkout`], naming the protocol-level payment instrument
    /// the token came from, so a 3DS2 pause can point back at it (UCP actions).
    pub async fn execute_checkout_for_instrument(
        &self,
        request: CheckoutRequest,
        payment_instrument_id: Option<String>,
    ) -> Result<TransactionResult, RunnerError> {
        let validation = validate_checkout_request(&request);
        if !validation.valid {
            return Err(RunnerError::Validation(validation.errors));
        }

        let idempotency_key = IdempotencyKey::from_parts(
            request.tenant_id.clone(),
            request.merchant_id.clone(),
            request.idempotency_key.clone(),
        );
        if let Some(state) = self.idempotency.claim(&idempotency_key).await? {
            return match state {
                IdempotencyState::InFlight => Err(RunnerError::AlreadyInFlight),
                IdempotencyState::Completed(result) => Ok(result),
            };
        }

        let cart = match self.settle_cart_for_checkout(&request).await {
            Ok(cart) => cart,
            Err(e) => {
                // Nothing was charged, so the caller keeps their idempotency key
                // and can retry once they have fixed the request.
                self.idempotency.release(&idempotency_key).await?;
                return Err(e);
            }
        };

        self.reserve_cart_lines(&request, &cart).await?;

        let mut checkout_state = CheckoutState::Received;
        checkout_state = next_checkout_state(checkout_state, CheckoutEvent::ValidatePassed)
            .ok_or(RunnerError::InvalidStateTransition)?;
        checkout_state = next_checkout_state(checkout_state, CheckoutEvent::PriceResolved)
            .ok_or(RunnerError::InvalidStateTransition)?;
        checkout_state = next_checkout_state(checkout_state, CheckoutEvent::TaxResolved)
            .ok_or(RunnerError::InvalidStateTransition)?;
        checkout_state = next_checkout_state(checkout_state, CheckoutEvent::GeoValidated)
            .ok_or(RunnerError::InvalidStateTransition)?;

        if let PolicyCheckResult::Rejected(errors) =
            self.policy.check_checkout(&request, cart.total_minor)
        {
            let result = TransactionResult {
                transaction_id: format!("txn_{}", Uuid::new_v4()),
                status: TransactionStatus::Rejected,
                totals_breakdown: totals_of(&cart),
                payment_reference: None,
                receipt_payload: None,
                correlation_id: Uuid::new_v4(),
                audit_trail_id: Some(errors.join(";")),
                payment_state: PaymentState::Failed,
                order_id: None,
                authentication: None,
            };
            self.reservation_store.release_cart(request.cart_id).await?;
            self.idempotency
                .complete(idempotency_key, result.clone())
                .await?;
            self.payment_state_store
                .put(result.transaction_id.clone(), result.payment_state)
                .await;
            return Ok(result);
        }

        let auth = match self
            .providers
            .payment
            .authorize_with_authentication(&request)
            .await?
        {
            AuthorizeOutcome::Completed(auth) => auth,
            AuthorizeOutcome::AuthenticationRequired(authentication)
                if self.providers.payment.supports_authentication() =>
            {
                let payment_handler_id = request.payment_intent.payment_handler_id.clone();
                return self
                    .pause_for_authentication(
                        request,
                        &cart,
                        checkout_state,
                        idempotency_key,
                        PaymentAuthentication {
                            payment_handler_id,
                            payment_instrument_id,
                            ..*authentication
                        },
                    )
                    .await;
            }
            AuthorizeOutcome::AuthenticationRequired(authentication) => {
                // A provider that asks for step-up without declaring it cannot be
                // resumed: decline rather than leave the buyer stuck.
                orchestrator_observability::incr("payment_authentication_unsupported_total");
                AuthResult {
                    authorized: false,
                    reference: authentication.authentication_id,
                }
            }
        };
        if !auth.authorized {
            return self
                .fail_checkout(
                    &request,
                    &cart,
                    idempotency_key,
                    TransactionStatus::AuthFailed,
                    Some(auth.reference),
                )
                .await;
        }

        checkout_state = next_checkout_state(checkout_state, CheckoutEvent::PaymentAuthorized)
            .ok_or(RunnerError::InvalidStateTransition)?;
        self.finish_authorized_checkout(
            &request,
            &cart,
            checkout_state,
            auth.reference,
            idempotency_key,
        )
        .await
    }

    /// Where the 3DS2 checkout of `cart_id` stands for `tenant_id`, resuming it
    /// first when the provider has finished the authentication. `None` when the
    /// cart has no 3DS2 checkout on record for that tenant.
    pub async fn checkout_outcome(
        &self,
        tenant_id: &str,
        cart_id: &CartId,
    ) -> Result<Option<TransactionResult>, RunnerError> {
        let Some(record) = self.authentication_record(tenant_id, cart_id).await else {
            return Ok(None);
        };
        if record.outcome.status != TransactionStatus::AuthenticationRequired {
            return Ok(Some(record.outcome));
        }
        self.resume_authentication(record, None).await.map(Some)
    }

    /// Resume the paused checkout of `cart_id` with a result the agent obtained
    /// itself (ACP delegate authentication). `None` when nothing is paused there.
    /// A checkout that already resumed returns its outcome unchanged.
    pub async fn submit_authentication_result(
        &self,
        tenant_id: &str,
        cart_id: &CartId,
        result: AuthenticationResult,
    ) -> Result<Option<TransactionResult>, RunnerError> {
        let Some(record) = self.authentication_record(tenant_id, cart_id).await else {
            return Ok(None);
        };
        if record.outcome.status != TransactionStatus::AuthenticationRequired {
            return Ok(Some(record.outcome));
        }
        self.resume_authentication(record, Some(result))
            .await
            .map(Some)
    }

    async fn authentication_record(
        &self,
        tenant_id: &str,
        cart_id: &CartId,
    ) -> Option<CheckoutAuthenticationRecord> {
        self.authentication_store
            .get(cart_id)
            .await
            .filter(|record| record.request.tenant_id == tenant_id)
    }

    async fn reserve_cart_lines(
        &self,
        request: &CheckoutRequest,
        cart: &CartProjection,
    ) -> Result<(), RunnerError> {
        for line in &cart.lines {
            self.reservation_store
                .reserve(
                    request.cart_id,
                    line.item_id.clone(),
                    line.quantity,
                    Duration::from_secs(300),
                )
                .await?;
        }
        Ok(())
    }

    /// Stop at `AuthenticationPending`: record the pause, answer the idempotency
    /// key with it (so a retry returns the pending step-up), keep the reservation.
    async fn pause_for_authentication(
        &self,
        request: CheckoutRequest,
        cart: &CartProjection,
        checkout_state: CheckoutState,
        idempotency_key: IdempotencyKey,
        authentication: PaymentAuthentication,
    ) -> Result<TransactionResult, RunnerError> {
        let state = next_checkout_state(checkout_state, CheckoutEvent::AuthenticationRequired)
            .ok_or(RunnerError::InvalidStateTransition)?;
        let authentication_id = authentication.authentication_id.clone();
        let result = TransactionResult {
            transaction_id: format!("txn_{}", Uuid::new_v4()),
            status: paused_status(state).ok_or(RunnerError::InvalidStateTransition)?,
            totals_breakdown: totals_of(cart),
            payment_reference: None,
            receipt_payload: None,
            correlation_id: Uuid::new_v4(),
            audit_trail_id: None,
            payment_state: PaymentState::AuthenticationPending,
            order_id: None,
            authentication: Some(Box::new(authentication)),
        };
        let cart_id = request.cart_id;
        self.authentication_store
            .put(CheckoutAuthenticationRecord {
                request,
                outcome: result.clone(),
                started_at: jiff::Timestamp::now().as_second(),
            })
            .await?;
        self.event_store
            .append_cart_event(
                cart_id,
                CartStreamEvent::PaymentAuthenticationRequired {
                    transaction_id: result.transaction_id.clone(),
                    authentication_id,
                },
            )
            .await?;
        self.idempotency
            .complete(idempotency_key, result.clone())
            .await?;
        self.payment_state_store
            .put(result.transaction_id.clone(), result.payment_state)
            .await;
        orchestrator_observability::incr("payment_authentication_challenges_total");
        Ok(result)
    }

    /// Finish a paused checkout: authorize with the authentication result, or
    /// fail it. One resume at a time per checkout, across replicas: the resume is
    /// claimed through the idempotency store under a key derived from the
    /// checkout's own, and a concurrent caller sees the pause until it lands.
    async fn resume_authentication(
        &self,
        record: CheckoutAuthenticationRecord,
        supplied: Option<AuthenticationResult>,
    ) -> Result<TransactionResult, RunnerError> {
        let request = &record.request;
        let idempotency_key = IdempotencyKey::from_parts(
            request.tenant_id.clone(),
            request.merchant_id.clone(),
            request.idempotency_key.clone(),
        );
        let resume_key = IdempotencyKey::from_parts(
            request.tenant_id.clone(),
            request.merchant_id.clone(),
            format!("{}#authentication", request.idempotency_key),
        );
        match self.idempotency.claim(&resume_key).await? {
            Some(IdempotencyState::Completed(result)) => return Ok(result),
            Some(IdempotencyState::InFlight) => return Ok(record.outcome),
            None => {}
        }
        let resumed = self
            .settle_authentication(&record, supplied, idempotency_key)
            .await;
        let (result, label) = match resumed {
            Ok(Some(settled)) => settled,
            Ok(None) => {
                self.idempotency.release(&resume_key).await?;
                return Ok(record.outcome);
            }
            Err(error) => {
                self.idempotency.release(&resume_key).await?;
                return Err(error);
            }
        };
        self.idempotency
            .complete(resume_key, result.clone())
            .await?;
        self.authentication_store
            .put(CheckoutAuthenticationRecord {
                outcome: result.clone(),
                ..record.clone()
            })
            .await?;
        self.event_store
            .append_cart_event(
                request.cart_id,
                CartStreamEvent::PaymentAuthenticationResolved {
                    outcome: label.to_string(),
                },
            )
            .await?;
        let waited = (jiff::Timestamp::now().as_second() - record.started_at).max(0);
        orchestrator_observability::incr(&format!("payment_authentication_outcome_{label}_total"));
        orchestrator_observability::observe_operation(
            "payment_authentication",
            label,
            waited as f64,
        );
        Ok(result)
    }

    /// The final outcome of a paused checkout and the authentication outcome
    /// label it is counted under, or `None` while the provider is still waiting
    /// on the buyer.
    async fn settle_authentication(
        &self,
        record: &CheckoutAuthenticationRecord,
        supplied: Option<AuthenticationResult>,
        idempotency_key: IdempotencyKey,
    ) -> Result<Option<(TransactionResult, &'static str)>, RunnerError> {
        let request = &record.request;
        let authentication = record
            .outcome
            .authentication
            .as_ref()
            .ok_or(RunnerError::InvalidStateTransition)?;
        let cart = self
            .event_store
            .get_cart_snapshot(&request.cart_id)
            .await
            .ok_or(RunnerError::CartNotFound)?;

        let waited = jiff::Timestamp::now().as_second() - record.started_at;
        if waited >= self.authentication_ttl.as_secs() as i64 {
            let state =
                next_checkout_state(CheckoutState::AuthenticationPending, CheckoutEvent::Timeout)
                    .ok_or(RunnerError::InvalidStateTransition)?;
            let status = terminal_status(state).ok_or(RunnerError::InvalidStateTransition)?;
            let failed = self
                .fail_checkout(request, &cart, idempotency_key, status, None)
                .await?;
            return Ok(Some((failed, "expired")));
        }

        let result = match supplied {
            Some(result) => result,
            None => match self
                .providers
                .payment
                .authentication_status(&authentication.authentication_id)
                .await?
            {
                AuthenticationStatus::Pending => return Ok(None),
                AuthenticationStatus::Completed(result) => result,
            },
        };
        let label = result.outcome.as_str();

        // The buyer authenticated the amount they were shown. A cart that has
        // changed since is not charged on the strength of that authentication.
        let unchanged = cart.version == request.cart_version
            && cart.total_minor == request.payment_intent.amount_minor;
        if !unchanged {
            orchestrator_observability::incr("payment_authentication_cart_changed_total");
        }
        let auth = if result.outcome.permits_authorization() && unchanged {
            Some(
                self.providers
                    .payment
                    .authorize_authenticated(request, &authentication.authentication_id, &result)
                    .await?,
            )
        } else {
            None
        };
        let Some(auth) = auth.filter(|auth| auth.authorized) else {
            let state = next_checkout_state(
                CheckoutState::AuthenticationPending,
                CheckoutEvent::PaymentFailed,
            )
            .ok_or(RunnerError::InvalidStateTransition)?;
            let status = terminal_status(state).ok_or(RunnerError::InvalidStateTransition)?;
            let failed = self
                .fail_checkout(request, &cart, idempotency_key, status, None)
                .await?;
            return Ok(Some((failed, label)));
        };

        self.reserve_cart_lines(request, &cart).await?;
        let state = next_checkout_state(
            CheckoutState::AuthenticationPending,
            CheckoutEvent::PaymentAuthorized,
        )
        .ok_or(RunnerError::InvalidStateTransition)?;
        let completed = self
            .finish_authorized_checkout(request, &cart, state, auth.reference, idempotency_key)
            .await?;
        Ok(Some((completed, label)))
    }

    /// Settle a checkout that will not be paid: release the reservation and
    /// answer the idempotency key with the failure.
    async fn fail_checkout(
        &self,
        request: &CheckoutRequest,
        cart: &CartProjection,
        idempotency_key: IdempotencyKey,
        status: TransactionStatus,
        payment_reference: Option<String>,
    ) -> Result<TransactionResult, RunnerError> {
        let failed = TransactionResult {
            transaction_id: format!("txn_{}", Uuid::new_v4()),
            status,
            totals_breakdown: totals_of(cart),
            payment_reference,
            receipt_payload: None,
            correlation_id: Uuid::new_v4(),
            audit_trail_id: None,
            payment_state: PaymentState::Failed,
            order_id: None,
            authentication: None,
        };
        self.reservation_store.release_cart(request.cart_id).await?;
        self.idempotency
            .complete(idempotency_key, failed.clone())
            .await?;
        self.payment_state_store
            .put(failed.transaction_id.clone(), failed.payment_state)
            .await;
        Ok(failed)
    }

    /// Commit, capture, place the order and generate the receipt for a checkout
    /// whose payment is authorized (`checkout_state` is `PaymentAuthorized`).
    async fn finish_authorized_checkout(
        &self,
        request: &CheckoutRequest,
        cart: &CartProjection,
        checkout_state: CheckoutState,
        payment_reference: String,
        idempotency_key: IdempotencyKey,
    ) -> Result<TransactionResult, RunnerError> {
        let committed = self
            .commit_store
            .commit(request.cart_id, Some(payment_reference))
            .await?;
        let capture = self
            .providers
            .payment
            .capture(&PaymentLifecycleRequest {
                tenant_id: request.tenant_id.clone(),
                merchant_id: request.merchant_id.clone(),
                transaction_id: committed.transaction_id.clone(),
                amount_minor: cart.total_minor,
                idempotency_key: request.idempotency_key.clone(),
            })
            .await?;
        let checkout_state = next_checkout_state(checkout_state, CheckoutEvent::Committed)
            .ok_or(RunnerError::InvalidStateTransition)?;

        let order_id = format!("ord_{}", Uuid::new_v4());
        self.order_store
            .put(OrderRecord {
                order_id: order_id.clone(),
                tenant_id: request.tenant_id.clone(),
                transaction_id: committed.transaction_id.clone(),
                checkout_id: request.cart_id,
                status: OrderStatus::Created,
                currency: request.currency.clone(),
                permalink_url: format!("/orders/{}", order_id),
                line_items: cart.lines.clone(),
                totals: totals_of(cart),
                events: vec![OrderEvent {
                    id: format!("evt_{}", Uuid::new_v4()),
                    event_type: "created".to_string(),
                    description: "Order created from committed checkout".to_string(),
                    occurred_at: jiff::Timestamp::now(),
                }],
                adjustments: Vec::new(),
                created_at: jiff::Timestamp::now(),
            })
            .await?;

        let mut result = TransactionResult {
            transaction_id: committed.transaction_id,
            status: terminal_status(
                next_checkout_state(
                    next_checkout_state(checkout_state, CheckoutEvent::ReceiptGenerated)
                        .ok_or(RunnerError::InvalidStateTransition)?,
                    CheckoutEvent::Complete,
                )
                .ok_or(RunnerError::InvalidStateTransition)?,
            )
            .ok_or(RunnerError::InvalidStateTransition)?,
            totals_breakdown: totals_of(cart),
            payment_reference: committed.payment_reference,
            receipt_payload: None,
            correlation_id: Uuid::new_v4(),
            audit_trail_id: None,
            payment_state: if capture.success {
                PaymentState::Captured
            } else {
                PaymentState::Failed
            },
            order_id: Some(order_id.clone()),
            authentication: None,
        };

        let receipt = self.providers.receipt.generate(cart, &result).await?;
        result.receipt_payload = Some(receipt.content);
        self.complete_cart(request.cart_id, &order_id).await?;
        self.reservation_store
            .finalize_cart(request.cart_id)
            .await?;
        self.outbox
            .enqueue(OutboxMessage {
                id: format!("msg_{}", Uuid::new_v4()),
                topic: "order.created".to_string(),
                payload: order_id,
                correlation_id: result.correlation_id.to_string(),
                attempts: 0,
                // Delivery is scoped to this tenant's own subscribers.
                tenant_id: Some(request.tenant_id.clone()),
            })
            .await?;

        self.idempotency
            .complete(idempotency_key, result.clone())
            .await?;
        self.payment_state_store
            .put(result.transaction_id.clone(), result.payment_state)
            .await;
        Ok(result)
    }

    /// Process one message from the outbox. If an [OutboxDeliverer] is set, delivery is attempted;
    /// on success the message is consumed; on failure attempts are incremented and the message is re-enqueued or moved to dead-letter.
    /// Without a deliverer, attempts are incremented and the message is re-enqueued or dead-lettered (queue churn only).
    pub async fn process_outbox_once(&self, max_attempts: u32) -> Result<(), RunnerError> {
        self.process_outbox_once_reporting(max_attempts).await?;
        Ok(())
    }

    /// Same as [`Self::process_outbox_once`] but reports what happened, so a
    /// caller driving the queue in a loop can pause after a failure instead of
    /// burning the whole attempt budget in a tight spin.
    ///
    /// The message is claimed rather than removed, and is only acknowledged once
    /// it has been delivered or dead-lettered: a process that dies mid-delivery
    /// costs a retry, not the event.
    pub async fn process_outbox_once_reporting(
        &self,
        max_attempts: u32,
    ) -> Result<OutboxOutcome, RunnerError> {
        let Some(mut msg) = self.outbox.claim().await? else {
            return Ok(OutboxOutcome::Idle);
        };
        let delivery_failed = if let Some(deliverer) = &self.outbox_deliverer {
            deliverer.deliver(&msg).await.is_err()
        } else {
            true
        };
        if delivery_failed {
            msg.attempts += 1;
            if msg.attempts > max_attempts {
                orchestrator_observability::incr("outbox_dead_letter_total");
                orchestrator_observability::observe_delivery_attempts(
                    "outbox_delivery",
                    "dead_letter",
                    msg.attempts,
                );
                let message_id = msg.id.clone();
                self.dead_letter.put(msg).await?;
                self.outbox.ack(&message_id).await?;
                return Ok(OutboxOutcome::DeadLettered);
            }
            let attempts = msg.attempts;
            self.outbox.release(msg).await?;
            return Ok(OutboxOutcome::Retrying { attempts });
        }
        // `attempts` counts prior failures, so the successful try is one more.
        orchestrator_observability::observe_delivery_attempts(
            "outbox_delivery",
            "success",
            msg.attempts + 1,
        );
        orchestrator_observability::incr("outbox_delivered_total");
        self.outbox.ack(&msg.id).await?;
        Ok(OutboxOutcome::Delivered)
    }

    /// Attach an optional outbox deliverer so that [Self::process_outbox_once] attempts real delivery.
    /// Returns a new Runner with the deliverer set (Runner is not mutated).
    pub fn with_outbox_deliverer(self, deliverer: Arc<dyn OutboxDeliverer>) -> Self {
        Self {
            outbox_deliverer: Some(deliverer),
            ..self
        }
    }

    /// List dead-letter entries (id, topic, correlation_id, attempts) for diagnostics.
    pub async fn list_dead_letter(&self) -> Vec<OutboxMessage> {
        self.dead_letter.list().await
    }

    /// Replay a message from dead-letter back to the outbox (attempts reset to 0).
    pub async fn replay_from_dead_letter(&self, message_id: &str) -> Result<bool, RunnerError> {
        if let Some(mut msg) = self.dead_letter.take(message_id).await? {
            msg.attempts = 0;
            self.outbox.enqueue(msg).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn accept_incoming_event_once(&self, message_id: &str) -> Result<bool, RunnerError> {
        Ok(self.inbox.accept_once(message_id).await?)
    }

    /// The cart's stored projection, for callers that must check who owns a cart
    /// before acting on it.
    pub async fn cart_snapshot(&self, cart_id: &CartId) -> Option<CartProjection> {
        self.event_store.get_cart_snapshot(cart_id).await
    }

    pub async fn outbox_len(&self) -> usize {
        self.outbox.len().await
    }

    pub async fn dead_letter_len(&self) -> usize {
        self.dead_letter.len().await
    }

    pub async fn capture_payment(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, RunnerError> {
        let r = self
            .providers
            .payment
            .capture(request)
            .await
            .map_err(RunnerError::Payment)?;
        if r.success {
            self.payment_state_store
                .put(request.transaction_id.clone(), PaymentState::Captured)
                .await;
        }
        Ok(r)
    }

    pub async fn void_payment(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, RunnerError> {
        let r = self
            .providers
            .payment
            .void(request)
            .await
            .map_err(RunnerError::Payment)?;
        if r.success {
            self.payment_state_store
                .put(request.transaction_id.clone(), PaymentState::Voided)
                .await;
        }
        Ok(r)
    }

    pub async fn refund_payment(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, RunnerError> {
        let r = self
            .providers
            .payment
            .refund(request)
            .await
            .map_err(RunnerError::Payment)?;
        if r.success {
            self.payment_state_store
                .put(request.transaction_id.clone(), PaymentState::Refunded)
                .await;
        }
        Ok(r)
    }

    /// Run reconciliation for the given transaction IDs: compare our stored payment state
    /// with the provider's view and return any mismatches.
    pub async fn run_reconciliation(&self, transaction_ids: &[String]) -> ReconciliationReport {
        let mut mismatches = Vec::new();
        for txn_id in transaction_ids {
            let our = self.payment_state_store.get(txn_id).await;
            let provider = self.providers.payment.get_payment_state(txn_id).await;
            if let (Some(our_s), Some(prov_s)) = (our, provider) {
                if our_s != prov_s {
                    mismatches.push(PaymentMismatch {
                        transaction_id: txn_id.clone(),
                        our_state: our_s,
                        provider_state: Some(prov_s),
                    });
                }
            }
        }
        ReconciliationReport { mismatches }
    }

    /// Read our stored payment state for one transaction.
    pub async fn get_payment_state(&self, transaction_id: &str) -> Option<PaymentState> {
        self.payment_state_store.get(transaction_id).await
    }

    /// Retrieve an order by ID.
    pub async fn get_order(&self, order_id: &str) -> Option<OrderRecord> {
        self.order_store.get(order_id).await
    }

    /// List orders for a given tenant, most recent first.
    pub async fn list_orders(&self, tenant_id: &str) -> Result<Vec<OrderRecord>, RunnerError> {
        self.order_store
            .list_by_tenant(tenant_id)
            .await
            .map_err(RunnerError::Store)
    }

    /// Register a webhook for event delivery.
    pub async fn register_webhook(
        &self,
        registration: WebhookRegistration,
    ) -> Result<(), RunnerError> {
        self.webhook_store
            .register(registration)
            .await
            .map_err(RunnerError::Store)
    }

    /// Unregister a webhook by ID. Returns true if it existed.
    pub async fn unregister_webhook(&self, id: &str) -> Result<bool, RunnerError> {
        self.webhook_store
            .unregister(id)
            .await
            .map_err(RunnerError::Store)
    }

    /// List webhooks for a tenant.
    pub async fn list_webhooks(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<WebhookRegistration>, RunnerError> {
        self.webhook_store
            .list_by_tenant(tenant_id)
            .await
            .map_err(RunnerError::Store)
    }

    /// Get the webhook store (for wiring the webhook deliverer).
    pub fn webhook_store(&self) -> Arc<dyn WebhookStore> {
        Arc::clone(&self.webhook_store)
    }

    /// Look up a catalog item by ID.
    pub async fn lookup_catalog_item(
        &self,
        item_id: &str,
    ) -> Result<provider_contracts::CatalogItem, RunnerError> {
        self.providers
            .catalog
            .get_item(item_id)
            .await
            .map_err(catalog_error)
    }

    /// Look up multiple catalog items by ID.
    pub async fn lookup_catalog_items(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<provider_contracts::CatalogItem>, RunnerError> {
        self.providers
            .catalog
            .lookup_items(item_ids)
            .await
            .map_err(catalog_error)
    }

    /// Search catalog items.
    pub async fn search_catalog_items(
        &self,
        query: Option<&str>,
    ) -> Result<Vec<provider_contracts::CatalogItem>, RunnerError> {
        self.providers
            .catalog
            .search_items(query)
            .await
            .map_err(catalog_error)
    }

    /// Record an AP2 mandate id as seen until expiry. Returns false on replay.
    pub async fn record_mandate(
        &self,
        mandate_id: &str,
        expires_at: i64,
    ) -> Result<bool, RunnerError> {
        Ok(self
            .mandate_dedupe_store
            .record_mandate(mandate_id, expires_at)
            .await?)
    }

    async fn mutate_and_recalculate(
        &self,
        cart_id: CartId,
        mut projection: CartProjection,
        primary_event: CartStreamEvent,
    ) -> Result<CartProjection, RunnerError> {
        self.transition_cart(cart_id, CartEvent::ItemChanged)
            .await?;
        self.event_store
            .append_cart_event(cart_id, primary_event)
            .await?;

        let priced_lines = self.providers.pricing.resolve_prices(&projection).await?;
        for priced in priced_lines {
            if let Some(line) = projection
                .lines
                .iter_mut()
                .find(|l| l.line_id == priced.line_id)
            {
                line.unit_price_minor = priced.unit_price_minor;
                line.total_minor = priced.total_minor;
            }
        }
        projection.subtotal_minor = projection.lines.iter().map(|l| l.total_minor).sum();
        self.transition_cart(cart_id, CartEvent::PricingResolved)
            .await?;
        self.event_store
            .append_cart_event(cart_id, CartStreamEvent::Repriced)
            .await?;

        let tax = self.providers.tax.resolve_tax(&projection).await?;
        projection.tax_minor = tax.total_tax_minor;
        self.apply_discounts(&mut projection).await?;
        self.transition_cart(cart_id, CartEvent::TaxResolved)
            .await?;
        self.event_store
            .append_cart_event(
                cart_id,
                CartStreamEvent::Retaxed {
                    tax_minor: tax.total_tax_minor,
                },
            )
            .await?;

        projection.geo_ok = self.check_geo(&projection).await?;
        self.transition_cart(cart_id, CartEvent::GeoValidated)
            .await?;
        self.event_store
            .append_cart_event(
                cart_id,
                CartStreamEvent::GeoChecked {
                    allowed: projection.geo_ok,
                },
            )
            .await?;

        self.event_store
            .put_cart_snapshot(projection.clone())
            .await?;
        Ok(projection)
    }

    /// Record that the cart's checkout placed `order_id`: the cart becomes
    /// `Completed` and refuses further changes. The payment has already
    /// moved, so a cart that cannot take the transition is counted, not failed.
    async fn complete_cart(&self, cart_id: CartId, order_id: &str) -> Result<(), RunnerError> {
        if let Some(mut cart) = self.event_store.get_cart_snapshot(&cart_id).await {
            cart.status = CartStatus::Completed;
            cart.order_id = Some(order_id.to_string());
            cart.version += 1;
            self.event_store.put_cart_snapshot(cart).await?;
        }
        self.event_store
            .append_cart_event(
                cart_id,
                CartStreamEvent::CheckoutCompleted {
                    order_id: order_id.to_string(),
                },
            )
            .await?;
        if self
            .transition_cart(cart_id, CartEvent::CompleteCheckout)
            .await
            .is_err()
        {
            orchestrator_observability::incr("cart_complete_transition_skipped_total");
        }
        Ok(())
    }

    async fn transition_cart(&self, cart_id: CartId, event: CartEvent) -> Result<(), RunnerError> {
        let current = self
            .event_store
            .get_cart_state(&cart_id)
            .await
            .ok_or(RunnerError::CartNotFound)?;
        let next = next_cart_state(current, event).ok_or(RunnerError::InvalidStateTransition)?;
        self.event_store.set_cart_state(cart_id, next).await?;
        Ok(())
    }

    /// Load the cart for a checkout, re-price it, and refuse to proceed unless the
    /// payment intent is for exactly what the cart now costs.
    ///
    /// The snapshot can be arbitrarily old: prices, tax rates and discount
    /// eligibility all move underneath it. Charging a stale snapshot total is how
    /// a merchant ends up under-collecting, so the provider round-trip is repeated
    /// here and the fresh total is the one that must be paid.
    async fn settle_cart_for_checkout(
        &self,
        request: &CheckoutRequest,
    ) -> Result<CartProjection, RunnerError> {
        let mut cart = self
            .event_store
            .get_cart_snapshot(&request.cart_id)
            .await
            .ok_or(RunnerError::CartNotFound)?;

        // A cart id is a bearer capability unless the owner is checked: a caller
        // authenticated for one tenant must not be able to check out another
        // tenant's cart.
        if let Some(owner) = cart.tenant_id.as_deref() {
            if owner != request.tenant_id {
                orchestrator_observability::incr("checkout_tenant_mismatch_total");
                return Err(RunnerError::CartTenantMismatch);
            }
        }
        // A completed checkout is never charged again, whatever the key.
        ensure_open(&cart)?;

        if cart.version != request.cart_version {
            return Err(RunnerError::CartVersionConflict {
                expected: request.cart_version,
                current: cart.version,
            });
        }

        let started = std::time::Instant::now();
        let repriced = self.reprice_for_checkout(&mut cart).await;
        orchestrator_observability::observe_operation(
            "checkout_reprice",
            if repriced.is_ok() { "success" } else { "error" },
            started.elapsed().as_secs_f64(),
        );
        repriced?;

        // The geo verdict is re-taken here and it is binding. Storing a
        // `geo_ok: false` cart and then completing the checkout anyway is how a
        // blocked destination used to get through.
        cart.geo_ok = self.check_geo(&cart).await?;
        self.event_store.put_cart_snapshot(cart.clone()).await?;
        if !cart.geo_ok {
            return Err(RunnerError::GeoBlocked);
        }

        if request.payment_intent.amount_minor != cart.total_minor {
            orchestrator_observability::incr("checkout_amount_mismatch_total");
            return Err(RunnerError::AmountMismatch {
                expected_minor: cart.total_minor,
                provided_minor: request.payment_intent.amount_minor,
            });
        }

        Ok(cart)
    }

    /// Refresh line prices, tax and discounts on a cart that is already at checkout.
    ///
    /// Unlike `mutate_and_recalculate` this emits no cart lifecycle events and does
    /// not advance the cart state machine: the cart is not changing, we are only
    /// re-reading what it costs right now.
    async fn reprice_for_checkout(&self, cart: &mut CartProjection) -> Result<(), RunnerError> {
        let priced_lines = self.providers.pricing.resolve_prices(cart).await?;
        for priced in priced_lines {
            if let Some(line) = cart.lines.iter_mut().find(|l| l.line_id == priced.line_id) {
                line.unit_price_minor = priced.unit_price_minor;
                line.total_minor = priced.total_minor;
            }
        }
        cart.subtotal_minor = cart.lines.iter().map(|l| l.total_minor).sum();

        let tax = self.providers.tax.resolve_tax(cart).await?;
        cart.tax_minor = tax.total_tax_minor;

        self.apply_discounts(cart).await
    }

    /// Ask the geo provider whether this cart may proceed, using the cart's own
    /// tenant, merchant and destination.
    async fn check_geo(&self, cart: &CartProjection) -> Result<bool, RunnerError> {
        let request = geo_check_request(cart);
        let started = std::time::Instant::now();
        let result = self.providers.geo.check(cart, &request).await;
        orchestrator_observability::observe_operation(
            "cart_geo_check",
            if result.is_ok() { "success" } else { "error" },
            started.elapsed().as_secs_f64(),
        );
        let allowed = result?.allowed;
        if !allowed {
            orchestrator_observability::incr("cart_geo_blocked_total");
        }
        Ok(allowed)
    }

    /// Re-evaluate the cart's adjustment codes and fold the result into the total.
    ///
    /// Runs after pricing, tax and fulfillment so the provider sees the amounts it
    /// is discounting, and so a discount can be clamped to what is actually owed.
    async fn apply_discounts(&self, projection: &mut CartProjection) -> Result<(), RunnerError> {
        let gross = projection.subtotal_minor + projection.tax_minor + projection.fulfillment_minor;

        if projection.adjustment_codes.is_empty() {
            projection.discounts.clear();
            projection.discount_minor = 0;
            projection.total_minor = gross;
            return Ok(());
        }

        let started = std::time::Instant::now();
        let result = self
            .providers
            .pricing
            .resolve_discounts(projection, &projection.adjustment_codes)
            .await;
        orchestrator_observability::observe_operation(
            "pricing_resolve_discounts",
            if result.is_ok() { "success" } else { "error" },
            started.elapsed().as_secs_f64(),
        );
        let discounts = result?;

        projection.discount_minor =
            orchestrator_core::discount::total_discount_minor(&discounts, gross);
        projection.discounts = discounts;
        projection.total_minor = gross - projection.discount_minor;

        if projection.discount_minor > 0 {
            orchestrator_observability::incr("cart_discount_applied_total");
        }
        Ok(())
    }

    async fn validate_adjustment(&self, code: &str) -> Result<(), RunnerError> {
        // Item-level discount codes are encoded as `item:<item_id>:<campaign>`.
        if let Some(item_id) = code
            .strip_prefix("item:")
            .and_then(|rest| rest.split(':').next())
            .filter(|item| !item.is_empty())
        {
            self.providers
                .catalog
                .get_item(item_id)
                .await
                .map_err(catalog_error)?;
        }
        Ok(())
    }
}

/// Build the request a geo provider sees when a cart is repriced.
///
/// There is no real checkout request at this point, so the cart itself supplies
/// the tenant, merchant and destination. Passing blanks here would hide the cart's
/// shipping country from the provider and quietly allow blocked destinations.
/// The cart a changing command targets; reads and creation change none.
fn mutated_cart(command: &CartCommand, cart_id: Option<CartId>) -> Option<CartId> {
    match command {
        CartCommand::CreateCart(_) | CartCommand::GetCart(_) => None,
        CartCommand::StartCheckout(payload) => Some(payload.cart_id),
        CartCommand::CancelCart(payload) => Some(payload.cart_id),
        _ => cart_id,
    }
}

/// Completed and canceled carts are final.
fn ensure_open(cart: &CartProjection) -> Result<(), RunnerError> {
    match cart.status {
        CartStatus::Completed => {
            orchestrator_observability::incr("cart_closed_refusals_total");
            Err(RunnerError::CheckoutCompleted)
        }
        CartStatus::Cancelled => {
            orchestrator_observability::incr("cart_closed_refusals_total");
            Err(RunnerError::CartCanceled)
        }
        _ => Ok(()),
    }
}

fn totals_of(cart: &CartProjection) -> TotalsBreakdown {
    TotalsBreakdown {
        subtotal_minor: cart.subtotal_minor,
        tax_minor: cart.tax_minor,
        discount_minor: cart.discount_minor,
        fulfillment_minor: cart.fulfillment_minor,
        total_minor: cart.total_minor,
    }
}

fn geo_check_request(cart: &CartProjection) -> CheckoutRequest {
    CheckoutRequest {
        tenant_id: cart.tenant_id.clone().unwrap_or_default(),
        merchant_id: cart.merchant_id.clone(),
        cart_id: cart.cart_id,
        cart_version: cart.version,
        currency: cart.currency.clone(),
        customer: None,
        location: cart.location_hint(),
        payment_intent: PaymentIntent {
            amount_minor: cart.total_minor,
            token_or_reference: String::new(),
            ap2_consent_proof: None,
            payment_handler_id: None,
            payment_method_type: None,
            mpp_method: None,
            mpp_intent: None,
        },
        idempotency_key: String::new(),
    }
}

/// What one pass over the outbox did, so a driving loop can pace itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxOutcome {
    /// Nothing was pending.
    Idle,
    /// Delivered and acknowledged.
    Delivered,
    /// Delivery failed; the message is queued again with this many attempts spent.
    Retrying { attempts: u32 },
    /// Out of attempts: the message moved to the dead-letter store.
    DeadLettered,
}

/// A catalog failure as a runner error, counted by kind: a missing item
/// (`catalog_item_not_found_total`) or an outage (`catalog_unavailable_total`).
fn catalog_error(error: provider_contracts::CatalogError) -> RunnerError {
    orchestrator_observability::incr(match &error {
        provider_contracts::CatalogError::NotFound(_) => "catalog_item_not_found_total",
        provider_contracts::CatalogError::Unavailable(_) => "catalog_unavailable_total",
    });
    RunnerError::Catalog(error)
}

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("cart id is required for this operation")]
    MissingCartId,
    #[error("cart was not found")]
    CartNotFound,
    #[error("cart line was not found")]
    LineNotFound,
    #[error("fulfillment option was not found")]
    FulfillmentOptionNotFound,
    #[error("fulfillment rating failed: {0}")]
    FulfillmentQuote(String),
    #[error("request validation failed: {0:?}")]
    Validation(Vec<String>),
    #[error("idempotent request is currently in-flight")]
    AlreadyInFlight,
    #[error("invalid deterministic state transition")]
    InvalidStateTransition,
    #[error("cart version conflict: request expected version {expected}, current cart version is {current}")]
    CartVersionConflict { expected: u64, current: u64 },
    #[error("cart belongs to another tenant")]
    CartTenantMismatch,
    #[error("the checkout is completed and can no longer change")]
    CheckoutCompleted,
    #[error("the cart is canceled and can no longer change")]
    CartCanceled,
    #[error("geo policy blocked this cart's destination")]
    GeoBlocked,
    #[error(
        "payment intent amount {provided_minor} does not match the cart total {expected_minor}"
    )]
    AmountMismatch {
        expected_minor: i64,
        provided_minor: i64,
    },
    #[error("unsupported non-exhaustive command variant")]
    UnsupportedCommand,
    #[error("store persistence error: {0}")]
    Store(#[from] StoreError),
    #[error("catalog provider error: {0}")]
    Catalog(#[from] provider_contracts::CatalogError),
    #[error("pricing provider error: {0}")]
    Pricing(#[from] provider_contracts::PricingError),
    #[error("tax provider error: {0}")]
    Tax(#[from] provider_contracts::TaxError),
    #[error("geo provider error: {0}")]
    Geo(#[from] provider_contracts::GeoError),
    #[error("payment provider error: {0}")]
    Payment(#[from] provider_contracts::PaymentError),
    #[error("receipt provider error: {0}")]
    Receipt(#[from] provider_contracts::ReceiptError),
}
