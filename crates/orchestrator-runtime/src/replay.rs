//! Stored responses for `Idempotency-Key` replay (ACP REST): the first
//! request with a key claims it, the response it ends with is kept until the
//! record expires, and a retry with the same key is answered from the store.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::store_error::StoreError;

/// A response kept for replay: its HTTP status and JSON body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayedResponse {
    pub status: u16,
    pub body: serde_json::Value,
}

/// What a key already holds. `fingerprint` identifies the request that
/// claimed it, so a retry can tell a replay from a key reused for another
/// request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResponseReplayState {
    InFlight {
        fingerprint: String,
    },
    Completed {
        fingerprint: String,
        response: ReplayedResponse,
    },
}

/// A state and when it expires (Unix seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseReplayRecord {
    pub state: ResponseReplayState,
    pub expires_at: i64,
}

#[async_trait]
pub trait ResponseReplayStore: Send + Sync {
    /// Claim `key` for the request `fingerprint` until `expires_at`. `None`
    /// means the caller now holds the key; otherwise the unexpired state the
    /// key already holds is returned and nothing changes.
    async fn claim(
        &self,
        key: &str,
        fingerprint: &str,
        expires_at: i64,
    ) -> Result<Option<ResponseReplayState>, StoreError>;
    /// Keep `response` as the answer for `key` until `expires_at`.
    async fn complete(
        &self,
        key: &str,
        fingerprint: &str,
        response: ReplayedResponse,
        expires_at: i64,
    ) -> Result<(), StoreError>;
    /// Drop an in-flight claim so the key can be used again; a stored
    /// response stays.
    async fn release(&self, key: &str) -> Result<(), StoreError>;
}

/// Claim `key` in a map of records: shared by the in-memory and file stores.
pub(crate) fn claim_in(
    records: &mut HashMap<String, ResponseReplayRecord>,
    key: &str,
    fingerprint: &str,
    expires_at: i64,
) -> Option<ResponseReplayState> {
    let now = jiff::Timestamp::now().as_second();
    records.retain(|_, record| record.expires_at > now);
    if let Some(record) = records.get(key) {
        return Some(record.state.clone());
    }
    records.insert(
        key.to_string(),
        ResponseReplayRecord {
            state: ResponseReplayState::InFlight {
                fingerprint: fingerprint.to_string(),
            },
            expires_at,
        },
    );
    None
}

/// Drop `key` from a map of records when it is only claimed.
pub(crate) fn release_in(records: &mut HashMap<String, ResponseReplayRecord>, key: &str) -> bool {
    let in_flight = matches!(
        records.get(key),
        Some(ResponseReplayRecord {
            state: ResponseReplayState::InFlight { .. },
            ..
        })
    );
    if in_flight {
        records.remove(key);
    }
    in_flight
}

pub(crate) fn completed_record(
    fingerprint: &str,
    response: ReplayedResponse,
    expires_at: i64,
) -> ResponseReplayRecord {
    ResponseReplayRecord {
        state: ResponseReplayState::Completed {
            fingerprint: fingerprint.to_string(),
            response,
        },
        expires_at,
    }
}

#[derive(Clone, Default)]
pub struct InMemoryResponseReplayStore {
    records: Arc<Mutex<HashMap<String, ResponseReplayRecord>>>,
}

#[async_trait]
impl ResponseReplayStore for InMemoryResponseReplayStore {
    async fn claim(
        &self,
        key: &str,
        fingerprint: &str,
        expires_at: i64,
    ) -> Result<Option<ResponseReplayState>, StoreError> {
        let mut records = self.records.lock().await;
        Ok(claim_in(&mut records, key, fingerprint, expires_at))
    }

    async fn complete(
        &self,
        key: &str,
        fingerprint: &str,
        response: ReplayedResponse,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        self.records.lock().await.insert(
            key.to_string(),
            completed_record(fingerprint, response, expires_at),
        );
        Ok(())
    }

    async fn release(&self, key: &str) -> Result<(), StoreError> {
        release_in(&mut *self.records.lock().await, key);
        Ok(())
    }
}
