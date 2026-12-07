//! File-backed store implementations using JSON files in a directory.

use async_trait::async_trait;
use orchestrator_core::contract::{PaymentState, *};
use orchestrator_core::state_machine::CartState;
use std::cmp::Reverse;
use std::path::Path;
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::authentication::{CheckoutAuthenticationRecord, CheckoutAuthenticationStore};
use crate::commit::CommitRecord;
use crate::effects::OutboxMessage;
use crate::events::CartStreamEvent;
use crate::idempotency::{IdempotencyKey, IdempotencyState};
use crate::inventory::{ReservationRecord, ReservationState};
use crate::payment_state::PaymentStateStore;
use crate::replay::{
    claim_in, completed_record, release_in, ReplayedResponse, ResponseReplayRecord,
    ResponseReplayState, ResponseReplayStore,
};
use crate::store_error::StoreError;
use crate::store_traits::*;
use crate::webhooks::{WebhookRegistration, WebhookStore};

fn cart_id_key(cart_id: &CartId) -> String {
    cart_id.0.to_string()
}

fn idempotency_key_str(k: &IdempotencyKey) -> String {
    format!("{}|{}|{}", k.tenant_id, k.merchant_id, k.key)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ReservationDto {
    cart_id: CartId,
    sku: String,
    quantity: u32,
    state: ReservationState,
    lease_until_secs: i64,
}

impl ReservationDto {
    fn to_record(&self) -> ReservationRecord {
        let now_secs = jiff::Timestamp::now().as_second();
        let remaining = (self.lease_until_secs - now_secs).max(0) as u64;
        ReservationRecord {
            cart_id: self.cart_id,
            sku: self.sku.clone(),
            quantity: self.quantity,
            state: self.state,
            lease_until: tokio::time::Instant::now() + std::time::Duration::from_secs(remaining),
        }
    }
}

pub struct PersistentStores {
    #[allow(dead_code)]
    base: std::path::PathBuf,
    event_store: std::sync::Arc<dyn EventStore>,
    idempotency: std::sync::Arc<dyn IdempotencyStore>,
    commit_store: std::sync::Arc<dyn CommitStore>,
    reservation_store: std::sync::Arc<dyn ReservationStore>,
    outbox: std::sync::Arc<dyn OutboxStore>,
    inbox: std::sync::Arc<dyn InboxStore>,
    dead_letter: std::sync::Arc<dyn DeadLetterStore>,
    order_store: std::sync::Arc<dyn OrderStore>,
    payment_state_store: std::sync::Arc<dyn PaymentStateStore>,
    mandate_dedupe_store: std::sync::Arc<dyn MandateDedupeStore>,
    webhook_store: std::sync::Arc<dyn WebhookStore>,
    authentication_store: std::sync::Arc<dyn CheckoutAuthenticationStore>,
    response_replay: std::sync::Arc<dyn ResponseReplayStore>,
}

impl PersistentStores {
    pub fn event_store(&self) -> std::sync::Arc<dyn EventStore> {
        std::sync::Arc::clone(&self.event_store)
    }
    pub fn idempotency(&self) -> std::sync::Arc<dyn IdempotencyStore> {
        std::sync::Arc::clone(&self.idempotency)
    }
    pub fn commit_store(&self) -> std::sync::Arc<dyn CommitStore> {
        std::sync::Arc::clone(&self.commit_store)
    }
    pub fn reservation_store(&self) -> std::sync::Arc<dyn ReservationStore> {
        std::sync::Arc::clone(&self.reservation_store)
    }
    pub fn outbox(&self) -> std::sync::Arc<dyn OutboxStore> {
        std::sync::Arc::clone(&self.outbox)
    }
    pub fn inbox(&self) -> std::sync::Arc<dyn InboxStore> {
        std::sync::Arc::clone(&self.inbox)
    }
    pub fn dead_letter(&self) -> std::sync::Arc<dyn DeadLetterStore> {
        std::sync::Arc::clone(&self.dead_letter)
    }
    pub fn order_store(&self) -> std::sync::Arc<dyn OrderStore> {
        std::sync::Arc::clone(&self.order_store)
    }
    pub fn payment_state_store(&self) -> std::sync::Arc<dyn PaymentStateStore> {
        std::sync::Arc::clone(&self.payment_state_store)
    }
    pub fn mandate_dedupe_store(&self) -> std::sync::Arc<dyn MandateDedupeStore> {
        std::sync::Arc::clone(&self.mandate_dedupe_store)
    }
    pub fn webhook_store(&self) -> std::sync::Arc<dyn WebhookStore> {
        std::sync::Arc::clone(&self.webhook_store)
    }
    pub fn authentication_store(&self) -> std::sync::Arc<dyn CheckoutAuthenticationStore> {
        std::sync::Arc::clone(&self.authentication_store)
    }
    pub fn response_replay(&self) -> std::sync::Arc<dyn ResponseReplayStore> {
        std::sync::Arc::clone(&self.response_replay)
    }
}

/// Open or create persistent stores at the given directory.
pub async fn open_persistent_stores(
    base_path: impl AsRef<Path>,
) -> Result<PersistentStores, std::io::Error> {
    let base = base_path.as_ref().to_path_buf();
    fs::create_dir_all(&base).await?;
    let event_store: std::sync::Arc<dyn EventStore> =
        std::sync::Arc::new(FileBackedEventStore::open(base.join("events")).await?);
    let idempotency: std::sync::Arc<dyn IdempotencyStore> =
        std::sync::Arc::new(FileBackedIdempotencyStore::open(base.join("idempotency.json")).await?);
    let commit_store: std::sync::Arc<dyn CommitStore> =
        std::sync::Arc::new(FileBackedCommitStore::open(base.join("commits.json")).await?);
    let reservation_store: std::sync::Arc<dyn ReservationStore> = std::sync::Arc::new(
        FileBackedReservationStore::open(base.join("reservations.json")).await?,
    );
    let outbox: std::sync::Arc<dyn OutboxStore> =
        std::sync::Arc::new(FileBackedOutboxStore::open(base.join("outbox.json")).await?);
    let inbox: std::sync::Arc<dyn InboxStore> =
        std::sync::Arc::new(FileBackedInboxStore::open(base.join("inbox.json")).await?);
    let dead_letter: std::sync::Arc<dyn DeadLetterStore> =
        std::sync::Arc::new(FileBackedDeadLetterStore::open(base.join("dead_letter.json")).await?);
    let order_store: std::sync::Arc<dyn OrderStore> =
        std::sync::Arc::new(FileBackedOrderStore::open(base.join("orders.json")).await?);
    let payment_state_store: std::sync::Arc<dyn PaymentStateStore> = std::sync::Arc::new(
        FileBackedPaymentStateStore::open(base.join("payment_state.json")).await?,
    );
    let mandate_dedupe_store: std::sync::Arc<dyn MandateDedupeStore> =
        std::sync::Arc::new(FileBackedMandateDedupeStore::open(base.join("mandates.json")).await?);
    let webhook_store: std::sync::Arc<dyn WebhookStore> =
        std::sync::Arc::new(FileBackedWebhookStore::open(base.join("webhooks.json")).await?);
    let authentication_store: std::sync::Arc<dyn CheckoutAuthenticationStore> = std::sync::Arc::new(
        FileBackedCheckoutAuthenticationStore::open(base.join("checkout_authentication.json"))
            .await?,
    );
    let response_replay: std::sync::Arc<dyn ResponseReplayStore> = std::sync::Arc::new(
        FileBackedResponseReplayStore::open(base.join("response_replay.json")).await?,
    );
    Ok(PersistentStores {
        base,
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
    })
}

// --- FileBackedResponseReplayStore ---

#[derive(Clone)]
struct FileBackedResponseReplayStore {
    path: std::path::PathBuf,
    records:
        std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, ResponseReplayRecord>>>,
}

impl FileBackedResponseReplayStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let records = load_json::<std::collections::HashMap<String, ResponseReplayRecord>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            records: std::sync::Arc::new(tokio::sync::Mutex::new(records)),
        })
    }
}

#[async_trait]
impl ResponseReplayStore for FileBackedResponseReplayStore {
    async fn claim(
        &self,
        key: &str,
        fingerprint: &str,
        expires_at: i64,
    ) -> Result<Option<ResponseReplayState>, StoreError> {
        let mut records = self.records.lock().await;
        let held = claim_in(&mut records, key, fingerprint, expires_at);
        if held.is_none() {
            save_json(&self.path, &*records).await?;
        }
        Ok(held)
    }

    async fn complete(
        &self,
        key: &str,
        fingerprint: &str,
        response: ReplayedResponse,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let mut records = self.records.lock().await;
        records.insert(
            key.to_string(),
            completed_record(fingerprint, response, expires_at),
        );
        save_json(&self.path, &*records).await?;
        Ok(())
    }

    async fn release(&self, key: &str) -> Result<(), StoreError> {
        let mut records = self.records.lock().await;
        if release_in(&mut records, key) {
            save_json(&self.path, &*records).await?;
        }
        Ok(())
    }
}

// --- FileBackedCheckoutAuthenticationStore ---

#[derive(Clone)]
struct FileBackedCheckoutAuthenticationStore {
    path: std::path::PathBuf,
    records: std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, CheckoutAuthenticationRecord>>,
    >,
}

impl FileBackedCheckoutAuthenticationStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let records =
            load_json::<std::collections::HashMap<String, CheckoutAuthenticationRecord>>(&path)
                .await
                .unwrap_or_default();
        Ok(Self {
            path,
            records: std::sync::Arc::new(tokio::sync::RwLock::new(records)),
        })
    }
}

#[async_trait]
impl CheckoutAuthenticationStore for FileBackedCheckoutAuthenticationStore {
    async fn put(&self, record: CheckoutAuthenticationRecord) -> Result<(), StoreError> {
        let mut guard = self.records.write().await;
        guard.insert(cart_id_key(&record.request.cart_id), record);
        save_json(&self.path, &*guard).await?;
        Ok(())
    }

    async fn get(&self, cart_id: &CartId) -> Option<CheckoutAuthenticationRecord> {
        self.records
            .read()
            .await
            .get(&cart_id_key(cart_id))
            .cloned()
    }
}

// --- FileBackedEventStore ---

#[derive(Clone)]
struct FileBackedEventStore {
    dir: std::path::PathBuf,
    cart_events: std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, Vec<CartStreamEvent>>>,
    >,
    cart_snapshots:
        std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, CartProjection>>>,
    cart_states: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, CartState>>>,
}

impl FileBackedEventStore {
    async fn open(dir: std::path::PathBuf) -> Result<Self, std::io::Error> {
        fs::create_dir_all(&dir).await?;
        let events_path = dir.join("cart_events.json");
        let snapshots_path = dir.join("cart_snapshots.json");
        let states_path = dir.join("cart_states.json");
        let cart_events = load_json(&events_path).await.unwrap_or_default();
        let cart_snapshots = load_json(&snapshots_path).await.unwrap_or_default();
        let cart_states = load_json(&states_path).await.unwrap_or_default();
        Ok(Self {
            dir,
            cart_events: std::sync::Arc::new(tokio::sync::RwLock::new(cart_events)),
            cart_snapshots: std::sync::Arc::new(tokio::sync::RwLock::new(cart_snapshots)),
            cart_states: std::sync::Arc::new(tokio::sync::RwLock::new(cart_states)),
        })
    }
    async fn save_events(&self) -> Result<(), std::io::Error> {
        let guard = self.cart_events.read().await;
        save_json(&self.dir.join("cart_events.json"), &*guard).await
    }
    async fn save_snapshots(&self) -> Result<(), std::io::Error> {
        let guard = self.cart_snapshots.read().await;
        save_json(&self.dir.join("cart_snapshots.json"), &*guard).await
    }
    async fn save_states(&self) -> Result<(), std::io::Error> {
        let guard = self.cart_states.read().await;
        save_json(&self.dir.join("cart_states.json"), &*guard).await
    }
}

#[async_trait]
impl EventStore for FileBackedEventStore {
    async fn append_cart_event(
        &self,
        cart_id: CartId,
        event: CartStreamEvent,
    ) -> Result<(), StoreError> {
        let key = cart_id_key(&cart_id);
        let mut guard = self.cart_events.write().await;
        guard.entry(key).or_default().push(event);
        drop(guard);
        self.save_events().await?;
        Ok(())
    }
    async fn put_cart_snapshot(&self, snapshot: CartProjection) -> Result<(), StoreError> {
        let key = cart_id_key(&snapshot.cart_id);
        let mut guard = self.cart_snapshots.write().await;
        guard.insert(key, snapshot);
        drop(guard);
        self.save_snapshots().await?;
        Ok(())
    }
    async fn get_cart_snapshot(&self, cart_id: &CartId) -> Option<CartProjection> {
        let guard = self.cart_snapshots.read().await;
        guard.get(&cart_id_key(cart_id)).cloned()
    }
    async fn get_cart_state(&self, cart_id: &CartId) -> Option<CartState> {
        let guard = self.cart_states.read().await;
        guard.get(&cart_id_key(cart_id)).copied()
    }
    async fn set_cart_state(&self, cart_id: CartId, state: CartState) -> Result<(), StoreError> {
        let key = cart_id_key(&cart_id);
        let mut guard = self.cart_states.write().await;
        guard.insert(key, state);
        drop(guard);
        self.save_states().await?;
        Ok(())
    }
}

// --- FileBackedIdempotencyStore ---

#[derive(Clone)]
struct FileBackedIdempotencyStore {
    path: std::path::PathBuf,
    inner: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, IdempotencyState>>>,
}

impl FileBackedIdempotencyStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let inner = load_json::<std::collections::HashMap<String, IdempotencyState>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(inner)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.inner.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl IdempotencyStore for FileBackedIdempotencyStore {
    async fn claim(&self, key: &IdempotencyKey) -> Result<Option<IdempotencyState>, StoreError> {
        let k = idempotency_key_str(key);
        let mut guard = self.inner.write().await;
        let out = match guard.get(&k).cloned() {
            Some(s) => Some(s),
            None => {
                guard.insert(k, IdempotencyState::InFlight);
                drop(guard);
                self.save().await?;
                None
            }
        };
        Ok(out)
    }
    async fn complete(
        &self,
        key: IdempotencyKey,
        result: orchestrator_core::contract::TransactionResult,
    ) -> Result<(), StoreError> {
        let mut guard = self.inner.write().await;
        guard.insert(
            idempotency_key_str(&key),
            IdempotencyState::Completed(result),
        );
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn release(&self, key: &IdempotencyKey) -> Result<(), StoreError> {
        let k = idempotency_key_str(key);
        let mut guard = self.inner.write().await;
        if !matches!(guard.get(&k), Some(IdempotencyState::InFlight)) {
            return Ok(());
        }
        guard.remove(&k);
        drop(guard);
        self.save().await?;
        Ok(())
    }
}

// --- FileBackedCommitStore ---

#[derive(Clone)]
struct FileBackedCommitStore {
    path: std::path::PathBuf,
    inner: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, CommitRecord>>>,
}

impl FileBackedCommitStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let inner = load_json::<std::collections::HashMap<String, CommitRecord>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(inner)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.inner.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl CommitStore for FileBackedCommitStore {
    async fn commit(
        &self,
        cart_id: CartId,
        payment_reference: Option<String>,
    ) -> Result<CommitRecord, StoreError> {
        let key = cart_id_key(&cart_id);
        let record = CommitRecord {
            transaction_id: format!("txn_{}", uuid::Uuid::new_v4()),
            cart_id,
            payment_reference,
        };
        let mut guard = self.inner.write().await;
        guard.insert(key, record.clone());
        drop(guard);
        self.save().await?;
        Ok(record)
    }
}

// --- FileBackedReservationStore ---

#[derive(Clone)]
struct FileBackedReservationStore {
    path: std::path::PathBuf,
    inner: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, ReservationDto>>>,
}

impl FileBackedReservationStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let inner = load_json::<std::collections::HashMap<String, ReservationDto>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(inner)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.inner.read().await;
        save_json(&self.path, &*guard).await
    }
    fn key(cart_id: CartId, sku: &str) -> String {
        format!("{}|{}", cart_id.0, sku)
    }
}

#[async_trait]
impl ReservationStore for FileBackedReservationStore {
    async fn reserve(
        &self,
        cart_id: CartId,
        sku: String,
        quantity: u32,
        ttl: std::time::Duration,
    ) -> Result<(), StoreError> {
        let lease_until_secs = jiff::Timestamp::now().as_second() + ttl.as_secs() as i64;
        let key = Self::key(cart_id, &sku);
        let dto = ReservationDto {
            cart_id,
            sku: sku.clone(),
            quantity,
            state: ReservationState::Reserved,
            lease_until_secs,
        };
        let mut guard = self.inner.write().await;
        guard.insert(key, dto);
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn finalize_cart(&self, cart_id: CartId) -> Result<(), StoreError> {
        let prefix = format!("{}|", cart_id.0);
        let mut guard = self.inner.write().await;
        for (k, v) in guard.iter_mut() {
            if k.starts_with(&prefix) {
                v.state = ReservationState::Finalized;
            }
        }
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn release_cart(&self, cart_id: CartId) -> Result<(), StoreError> {
        let prefix = format!("{}|", cart_id.0);
        let mut guard = self.inner.write().await;
        for (k, v) in guard.iter_mut() {
            if k.starts_with(&prefix) {
                v.state = ReservationState::Released;
            }
        }
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn sweep_expired(&self) -> Result<usize, StoreError> {
        let now = jiff::Timestamp::now().as_second();
        let mut guard = self.inner.write().await;
        let mut count = 0;
        for v in guard.values_mut() {
            if v.state == ReservationState::Reserved && v.lease_until_secs <= now {
                v.state = ReservationState::Expired;
                count += 1;
            }
        }
        drop(guard);
        self.save().await?;
        Ok(count)
    }
    async fn by_cart(&self, cart_id: CartId) -> Vec<ReservationRecord> {
        let prefix = format!("{}|", cart_id.0);
        let guard = self.inner.read().await;
        guard
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, dto)| dto.to_record())
            .collect()
    }
}

// --- FileBackedOutboxStore ---

#[derive(Clone)]
struct FileBackedOutboxStore {
    path: std::path::PathBuf,
    queue: std::sync::Arc<tokio::sync::RwLock<std::collections::VecDeque<OutboxMessage>>>,
}

impl FileBackedOutboxStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let queue = load_json::<std::collections::VecDeque<OutboxMessage>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            queue: std::sync::Arc::new(tokio::sync::RwLock::new(queue)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.queue.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl OutboxStore for FileBackedOutboxStore {
    async fn enqueue(&self, message: OutboxMessage) -> Result<(), StoreError> {
        let mut guard = self.queue.write().await;
        guard.push_back(message);
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn dequeue(&self) -> Result<Option<OutboxMessage>, StoreError> {
        let mut guard = self.queue.write().await;
        let msg = guard.pop_front();
        drop(guard);
        if msg.is_some() {
            self.save().await?;
        }
        Ok(msg)
    }
    async fn len(&self) -> usize {
        self.queue.read().await.len()
    }
}

// --- FileBackedInboxStore ---

#[derive(Clone)]
struct FileBackedInboxStore {
    path: std::path::PathBuf,
    seen: std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
}

impl FileBackedInboxStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let seen = load_json::<std::collections::HashSet<String>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            seen: std::sync::Arc::new(tokio::sync::RwLock::new(seen)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.seen.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl InboxStore for FileBackedInboxStore {
    async fn accept_once(&self, message_id: &str) -> Result<bool, StoreError> {
        let mut guard = self.seen.write().await;
        let inserted = guard.insert(message_id.to_string());
        drop(guard);
        if inserted {
            self.save().await?;
        }
        Ok(inserted)
    }
}

// --- FileBackedDeadLetterStore ---

#[derive(Clone)]
struct FileBackedDeadLetterStore {
    path: std::path::PathBuf,
    records: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, OutboxMessage>>>,
}

impl FileBackedDeadLetterStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let records = load_json::<std::collections::HashMap<String, OutboxMessage>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            records: std::sync::Arc::new(tokio::sync::RwLock::new(records)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.records.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl DeadLetterStore for FileBackedDeadLetterStore {
    async fn put(&self, message: OutboxMessage) -> Result<(), StoreError> {
        let mut guard = self.records.write().await;
        guard.insert(message.id.clone(), message);
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn len(&self) -> usize {
        self.records.read().await.len()
    }
    async fn list(&self) -> Vec<OutboxMessage> {
        self.records.read().await.values().cloned().collect()
    }
    async fn take(&self, message_id: &str) -> Result<Option<OutboxMessage>, StoreError> {
        let mut guard = self.records.write().await;
        let msg = guard.remove(message_id);
        drop(guard);
        if msg.is_some() {
            self.save().await?;
        }
        Ok(msg)
    }
}

// --- FileBackedOrderStore ---

#[derive(Clone)]
struct FileBackedOrderStore {
    path: std::path::PathBuf,
    records: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, OrderRecord>>>,
}

impl FileBackedOrderStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let records = load_json::<std::collections::HashMap<String, OrderRecord>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            records: std::sync::Arc::new(tokio::sync::RwLock::new(records)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.records.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl OrderStore for FileBackedOrderStore {
    async fn put(&self, record: OrderRecord) -> Result<(), StoreError> {
        let mut guard = self.records.write().await;
        guard.insert(record.order_id.clone(), record);
        drop(guard);
        self.save().await?;
        Ok(())
    }
    async fn get(&self, order_id: &str) -> Option<OrderRecord> {
        self.records.read().await.get(order_id).cloned()
    }
    async fn list_by_tenant(&self, tenant_id: &str) -> Result<Vec<OrderRecord>, StoreError> {
        let guard = self.records.read().await;
        let mut orders: Vec<OrderRecord> = guard
            .values()
            .filter(|r| r.tenant_id == tenant_id)
            .cloned()
            .collect();
        orders.sort_by_key(|order| Reverse(order.created_at));
        Ok(orders)
    }
    async fn append_event(
        &self,
        order_id: &str,
        event: OrderEvent,
    ) -> Result<Option<OrderRecord>, StoreError> {
        let mut guard = self.records.write().await;
        let record = match guard.get_mut(order_id) {
            Some(r) => r,
            None => return Ok(None),
        };
        record.events.push(event);
        let out = record.clone();
        drop(guard);
        self.save().await?;
        Ok(Some(out))
    }
    async fn add_adjustment(
        &self,
        order_id: &str,
        adjustment: OrderAdjustment,
    ) -> Result<Option<OrderRecord>, StoreError> {
        let mut guard = self.records.write().await;
        let record = match guard.get_mut(order_id) {
            Some(r) => r,
            None => return Ok(None),
        };
        record.adjustments.push(adjustment);
        let out = record.clone();
        drop(guard);
        self.save().await?;
        Ok(Some(out))
    }
    async fn update_status(
        &self,
        order_id: &str,
        status: OrderStatus,
    ) -> Result<Option<OrderRecord>, StoreError> {
        let mut guard = self.records.write().await;
        let record = match guard.get_mut(order_id) {
            Some(r) => r,
            None => return Ok(None),
        };
        record.status = status;
        let out = record.clone();
        drop(guard);
        self.save().await?;
        Ok(Some(out))
    }
}

// --- FileBackedPaymentStateStore ---

#[derive(Clone)]
struct FileBackedPaymentStateStore {
    path: std::path::PathBuf,
    inner: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, PaymentState>>>,
}

impl FileBackedPaymentStateStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let inner = load_json::<std::collections::HashMap<String, PaymentState>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(inner)),
        })
    }
    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.inner.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl PaymentStateStore for FileBackedPaymentStateStore {
    async fn put(&self, transaction_id: String, state: PaymentState) {
        let mut guard = self.inner.write().await;
        guard.insert(transaction_id, state);
        drop(guard);
        if let Err(error) = self.save().await {
            eprintln!("failed to persist payment state: {}", error);
        }
    }
    async fn get(&self, transaction_id: &str) -> Option<PaymentState> {
        let guard = self.inner.read().await;
        guard.get(transaction_id).copied()
    }
}

// --- FileBackedMandateDedupeStore ---

#[derive(Clone)]
struct FileBackedMandateDedupeStore {
    path: std::path::PathBuf,
    seen: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, i64>>>,
}

impl FileBackedMandateDedupeStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let seen = load_json::<std::collections::HashMap<String, i64>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            seen: std::sync::Arc::new(tokio::sync::RwLock::new(seen)),
        })
    }

    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.seen.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl MandateDedupeStore for FileBackedMandateDedupeStore {
    async fn record_mandate(&self, mandate_id: &str, expires_at: i64) -> Result<bool, StoreError> {
        let mut guard = self.seen.write().await;
        let now = jiff::Timestamp::now().as_second();
        guard.retain(|_, expiry| *expiry > now);
        if guard.contains_key(mandate_id) {
            return Ok(false);
        }
        guard.insert(mandate_id.to_string(), expires_at);
        drop(guard);
        self.save().await?;
        Ok(true)
    }
}

// --- FileBackedWebhookStore ---

#[derive(Clone)]
struct FileBackedWebhookStore {
    path: std::path::PathBuf,
    records:
        std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, WebhookRegistration>>>,
}

impl FileBackedWebhookStore {
    async fn open(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        let records = load_json::<std::collections::HashMap<String, WebhookRegistration>>(&path)
            .await
            .unwrap_or_default();
        Ok(Self {
            path,
            records: std::sync::Arc::new(tokio::sync::RwLock::new(records)),
        })
    }

    async fn save(&self) -> Result<(), std::io::Error> {
        let guard = self.records.read().await;
        save_json(&self.path, &*guard).await
    }
}

#[async_trait]
impl WebhookStore for FileBackedWebhookStore {
    async fn register(&self, registration: WebhookRegistration) -> Result<(), StoreError> {
        self.records
            .write()
            .await
            .insert(registration.id.clone(), registration);
        self.save().await?;
        Ok(())
    }

    async fn unregister(&self, id: &str) -> Result<bool, StoreError> {
        let removed = self.records.write().await.remove(id).is_some();
        if removed {
            self.save().await?;
        }
        Ok(removed)
    }

    async fn list_by_tenant(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<WebhookRegistration>, StoreError> {
        let guard = self.records.read().await;
        Ok(guard
            .values()
            .filter(|r| r.tenant_id == tenant_id)
            .cloned()
            .collect())
    }

    async fn get(&self, id: &str) -> Result<Option<WebhookRegistration>, StoreError> {
        Ok(self.records.read().await.get(id).cloned())
    }

    async fn list_active_for_topic(
        &self,
        tenant_id: &str,
        topic: &str,
    ) -> Result<Vec<WebhookRegistration>, StoreError> {
        let guard = self.records.read().await;
        Ok(guard
            .values()
            .filter(|r| {
                r.active
                    && r.tenant_id == tenant_id
                    && r.event_filter
                        .as_ref()
                        .is_none_or(|f| f.iter().any(|t| t == topic))
            })
            .cloned()
            .collect())
    }
}

// --- Helpers ---

async fn load_json<T: serde::de::DeserializeOwned + Default>(
    path: &std::path::Path,
) -> Result<T, std::io::Error> {
    let data = match fs::read(path).await {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&data)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

async fn save_json<T: serde::Serialize>(
    path: &std::path::Path,
    value: &T,
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let data = serde_json::to_string_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut f = fs::File::create(path).await?;
    f.write_all(data.as_bytes()).await?;
    f.sync_all().await?;
    Ok(())
}
