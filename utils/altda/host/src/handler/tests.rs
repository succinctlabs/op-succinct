//! Check the boundaries between the witness KV, the shared cache and the DA server.

use super::*;
use axum::{http::StatusCode, routing::get, Router};
use kona_host::MemoryKeyValueStore;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::{net::TcpListener, sync::RwLock};

fn memory_store() -> SharedKeyValueStore {
    Arc::new(RwLock::new(MemoryKeyValueStore::new()))
}

#[tokio::test]
async fn duplicate_commitment_hint_fetches_from_da_server_once() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new().fallback(get(move || async move {
        count.fetch_add(1, Ordering::SeqCst);
        "data"
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let hash = keccak256(b"data").0;
    let cache = BatchCache::default();
    let kv = memory_store();
    let client = reqwest::Client::new();
    // Poll both misses before the mock server can return the first response.
    tokio::try_join!(
        fetch_keccak256_commitment(hash, &cache, &url, &client, kv.clone()),
        fetch_keccak256_commitment(hash, &cache, &url, &client, memory_store()),
    )?;
    // A replay in the same witness must still hit the KV after shared cache eviction.
    cache.entries.invalidate(&hash).await;
    fetch_keccak256_commitment(hash, &cache, &url, &client, kv.clone()).await?;
    server.abort();

    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        kv.read().await.get(PreimageKey::new_keccak256(hash).into()),
        Some(b"data".to_vec())
    );
    Ok(())
}

#[tokio::test]
async fn failed_or_mismatched_responses_leave_both_caches_empty() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new().fallback(get(move || async move {
        match count.fetch_add(1, Ordering::SeqCst) {
            0 => (StatusCode::SERVICE_UNAVAILABLE, "retry"),
            1 => (StatusCode::OK, "wrong"),
            _ => (StatusCode::OK, "data"),
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let hash = keccak256(b"data").0;
    let cache = BatchCache::default();
    let kv = memory_store();
    let client = reqwest::Client::new();
    let key = PreimageKey::new_keccak256(hash).into();
    for _ in 0..2 {
        assert!(fetch_keccak256_commitment(hash, &cache, &url, &client, kv.clone()).await.is_err());
        assert!(kv.read().await.get(key).is_none());
        assert!(cache.entries.get(&hash).await.is_none());
    }
    fetch_keccak256_commitment(hash, &cache, &url, &client, kv.clone()).await?;
    assert_eq!(kv.read().await.get(key), Some(b"data".to_vec()));
    // Kona uses the first byte for the key type. The shared cache must use all 32 hash bytes.
    let mut other = hash;
    other[0] ^= 1;
    assert!(fetch_keccak256_commitment(other, &cache, &url, &client, memory_store())
        .await
        .is_err());
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    server.abort();
    Ok(())
}
