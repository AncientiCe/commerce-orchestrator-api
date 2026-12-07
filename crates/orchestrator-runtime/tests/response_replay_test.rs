//! The response replay store behind ACP `Idempotency-Key` replay: the first
//! request claims a key, a retry sees the claim (in flight) or the stored
//! response (completed), failures release the key, and records expire.

use std::sync::Arc;

use orchestrator_runtime::persistence::open_persistent_stores;
use orchestrator_runtime::{
    InMemoryResponseReplayStore, ReplayedResponse, ResponseReplayState, ResponseReplayStore,
};
use serde_json::json;

fn later() -> i64 {
    jiff::Timestamp::now().as_second() + 3600
}

fn response() -> ReplayedResponse {
    ReplayedResponse {
        status: 201,
        body: json!({ "id": "cs_1", "status": "ready_for_payment" }),
    }
}

async fn claims_replays_and_releases(store: Arc<dyn ResponseReplayStore>) {
    assert_eq!(store.claim("k1", "fp-a", later()).await.unwrap(), None);
    assert_eq!(
        store.claim("k1", "fp-b", later()).await.unwrap(),
        Some(ResponseReplayState::InFlight {
            fingerprint: "fp-a".to_string()
        }),
        "a second claim sees the first one in flight, with its fingerprint"
    );

    store
        .complete("k1", "fp-a", response(), later())
        .await
        .unwrap();
    assert_eq!(
        store.claim("k1", "fp-a", later()).await.unwrap(),
        Some(ResponseReplayState::Completed {
            fingerprint: "fp-a".to_string(),
            response: response(),
        })
    );
    store.release("k1").await.unwrap();
    assert!(
        matches!(
            store.claim("k1", "fp-a", later()).await.unwrap(),
            Some(ResponseReplayState::Completed { .. })
        ),
        "release only drops an in-flight claim, never a stored response"
    );

    assert_eq!(store.claim("k2", "fp", later()).await.unwrap(), None);
    store.release("k2").await.unwrap();
    assert_eq!(
        store.claim("k2", "fp", later()).await.unwrap(),
        None,
        "a released key can be claimed again"
    );

    let past = jiff::Timestamp::now().as_second() - 1;
    assert_eq!(store.claim("k3", "fp", past).await.unwrap(), None);
    store.complete("k3", "fp", response(), past).await.unwrap();
    assert_eq!(
        store.claim("k3", "fp", later()).await.unwrap(),
        None,
        "an expired record is gone"
    );
}

#[tokio::test]
async fn in_memory_store_claims_replays_and_releases() {
    claims_replays_and_releases(Arc::new(InMemoryResponseReplayStore::default())).await;
}

#[tokio::test]
async fn file_backed_store_claims_replays_and_releases() {
    let dir = std::env::temp_dir().join(format!("replay-{}", uuid::Uuid::new_v4()));
    let stores = open_persistent_stores(&dir).await.unwrap();
    claims_replays_and_releases(stores.response_replay()).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn file_backed_responses_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("replay-{}", uuid::Uuid::new_v4()));
    {
        let stores = open_persistent_stores(&dir).await.unwrap();
        let store = stores.response_replay();
        assert_eq!(store.claim("k", "fp", later()).await.unwrap(), None);
        store
            .complete("k", "fp", response(), later())
            .await
            .unwrap();
    }
    let reopened = open_persistent_stores(&dir).await.unwrap();
    assert_eq!(
        reopened
            .response_replay()
            .claim("k", "fp", later())
            .await
            .unwrap(),
        Some(ResponseReplayState::Completed {
            fingerprint: "fp".to_string(),
            response: response(),
        })
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
