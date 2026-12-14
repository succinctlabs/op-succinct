//! Exercise independent Kona preimage servers against the same AltDA endpoint.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use alloy_primitives::{hex, keccak256};
use anyhow::Result;
use axum::{routing::get, Router};
use kona_preimage::{
    BidirectionalChannel, HintWriter, OracleReader, PreimageKey, PreimageOracleClient,
};
use kona_proof::Hint;
use op_succinct_altda_client_utils::{data_source::KECCAK256_COMMITMENT_TYPE, hint::AltDAHintType};
use op_succinct_altda_host_utils::cfg::AltDAChainHost;
use tokio::{net::TcpListener, time::timeout};

const BATCH: &[u8] = b"batch shared by adjacent ranges";

async fn read_batch(cfg: &AltDAChainHost) -> Result<()> {
    let hint = BidirectionalChannel::new()?;
    let preimage = BidirectionalChannel::new()?;
    let server = cfg.start_server(hint.host, preimage.host).await?;
    let hints = HintWriter::new(hint.client);
    let hash = keccak256(BATCH);
    Hint::new(AltDAHintType::AltDACommitment, vec![KECCAK256_COMMITMENT_TYPE])
        .with_data(hash)
        .send(&hints)
        .await?;
    let data = OracleReader::new(preimage.client).get(PreimageKey::new_keccak256(hash.0)).await?;
    server.abort();
    assert_eq!(data, BATCH);
    Ok(())
}

#[tokio::test]
async fn overlapping_witnesses_download_a_shared_batch_once() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new()
        .route("/eth/v1/beacon/genesis", get(|| async { r#"{"data":{"genesis_time":"10"}}"# }))
        .route("/eth/v1/config/spec", get(|| async { r#"{"data":{"SECONDS_PER_SLOT":"12"}}"# }))
        .route(
            &format!("/get/0x00{}", hex::encode(keccak256(BATCH))),
            get(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                BATCH
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut cfg = AltDAChainHost::default();
    cfg.single_host.l1_node_address = Some(url.clone());
    cfg.single_host.l2_node_address = Some(url.clone());
    cfg.single_host.l1_beacon_address = Some(url.clone());
    cfg.altda_server_url = Some(url);

    // Each server must populate its own KV, including a witness that starts after the others.
    timeout(Duration::from_secs(10), async {
        let other = cfg.clone();
        tokio::try_join!(
            read_batch(&cfg),
            read_batch(&other),
            read_batch(&cfg),
            read_batch(&other)
        )?;
        read_batch(&cfg).await
    })
    .await??;
    server.abort();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    Ok(())
}
