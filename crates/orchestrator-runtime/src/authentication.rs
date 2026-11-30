//! Checkouts paused for 3DS2 authentication.
//!
//! A paused checkout keeps the request it was started with, so it can resume
//! exactly as asked once the authentication result is known, and the outcome it
//! currently stands at: the pause itself, then the final result.

use crate::store_error::StoreError;
use async_trait::async_trait;
use orchestrator_core::contract::{CartId, CheckoutRequest, TransactionResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// One cart's 3DS2 checkout: the request, where it stands, and when it paused.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutAuthenticationRecord {
    pub request: CheckoutRequest,
    /// `AuthenticationRequired` while paused; the final result afterwards.
    pub outcome: TransactionResult,
    /// Epoch seconds when the provider asked for authentication.
    pub started_at: i64,
}

/// Paused 3DS2 checkouts, one per cart (a later checkout of the cart replaces it).
#[async_trait]
pub trait CheckoutAuthenticationStore: Send + Sync {
    async fn put(&self, record: CheckoutAuthenticationRecord) -> Result<(), StoreError>;
    async fn get(&self, cart_id: &CartId) -> Option<CheckoutAuthenticationRecord>;
}

#[derive(Clone, Default)]
pub struct InMemoryCheckoutAuthenticationStore {
    inner: Arc<RwLock<HashMap<CartId, CheckoutAuthenticationRecord>>>,
}

#[async_trait]
impl CheckoutAuthenticationStore for InMemoryCheckoutAuthenticationStore {
    async fn put(&self, record: CheckoutAuthenticationRecord) -> Result<(), StoreError> {
        self.inner
            .write()
            .await
            .insert(record.request.cart_id, record);
        Ok(())
    }

    async fn get(&self, cart_id: &CartId) -> Option<CheckoutAuthenticationRecord> {
        self.inner.read().await.get(cart_id).cloned()
    }
}
