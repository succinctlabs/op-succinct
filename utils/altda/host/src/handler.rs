//! `HintHandler` for the `AltDAChainHost`.
//!
//! Routes standard kona hints to `SingleChainHintHandler` and handles `altda-commitment`
//! hints by fetching batch data from the DA server and storing it in the preimage oracle.

use alloy_primitives::hex;
use anyhow::{bail, ensure, Result};
use async_trait::async_trait;
use kona_host::{
    single::SingleChainHintHandler, HintHandler, OnlineHostBackendCfg, SharedKeyValueStore,
};
use kona_preimage::PreimageKey;
use kona_proof::Hint;
use op_succinct_altda_client_utils::data_source::{
    GENERIC_COMMITMENT_TYPE, KECCAK256_COMMITMENT_TYPE,
};
use tracing::info;

use crate::cfg::{AltDAChainHost, AltDAChainProviders, AltDAExtendedHintType};

/// The `HintHandler` for the `AltDAChainHost`.
///
/// Routes hints based on their type:
/// - Standard kona hints (`L1BlockHeader`, `L1Transactions`, etc.) are delegated to
///   `SingleChainHintHandler`.
/// - `AltDACommitment` hints are handled by fetching batch data from the DA server.
#[derive(Debug, Clone, Copy)]
pub struct AltDAHintHandler;

#[async_trait]
impl HintHandler for AltDAHintHandler {
    type Cfg = AltDAChainHost;

    async fn fetch_hint(
        hint: Hint<<Self::Cfg as OnlineHostBackendCfg>::HintType>,
        cfg: &Self::Cfg,
        providers: &<Self::Cfg as OnlineHostBackendCfg>::Providers,
        kv: SharedKeyValueStore,
    ) -> Result<()> {
        match hint.ty {
            AltDAExtendedHintType::Standard(ty) => {
                let inner_hint = Hint { ty, data: hint.data };
                SingleChainHintHandler::fetch_hint(
                    inner_hint,
                    &cfg.single_host,
                    &providers.inner_providers,
                    kv,
                )
                .await
            }
            AltDAExtendedHintType::AltDACommitment => {
                fetch_altda_commitment(&hint, providers, kv).await
            }
        }
    }
}

/// Fetches batch data from the DA server for an AltDA commitment hint.
///
/// The hint data contains the encoded commitment: `[commitment_type_byte][commitment_data...]`.
/// This is the same encoding as Go's `CommitmentData.Encode()`, which is used directly in the
/// DA server's GET endpoint URL.
///
/// For Keccak256 commitments (type `0x00`), the commitment data is a 32-byte keccak256 hash.
/// The resolved batch data is stored in the KV store under `PreimageKey::new_keccak256(hash)`,
/// which matches what the client reads via `oracle.get(PreimageKey::new_keccak256(hash))`.
///
/// DA server endpoint: `GET {da_server_url}/get/0x{hex(encoded_commitment)}`
/// This matches Go's `DAClient.GetInput`: `fmt.Sprintf("%s/get/0x%x", c.url, comm.Encode())`
async fn fetch_altda_commitment(
    hint: &Hint<AltDAExtendedHintType>,
    providers: &AltDAChainProviders,
    kv: SharedKeyValueStore,
) -> Result<()> {
    let encoded_commitment = &hint.data;

    ensure!(!encoded_commitment.is_empty(), "AltDA commitment hint data is empty");

    let commitment_type = encoded_commitment[0];
    let commitment_data = &encoded_commitment[1..];

    match commitment_type {
        KECCAK256_COMMITMENT_TYPE => {
            ensure!(
                commitment_data.len() == 32,
                "Keccak256 commitment must be 32 bytes, got {}",
                commitment_data.len()
            );

            let commitment_hash: [u8; 32] =
                commitment_data.try_into().expect("length already validated as 32");

            fetch_keccak256_commitment(
                commitment_hash,
                encoded_commitment,
                &providers.da_server_url,
                &providers.http_client,
                kv,
            )
            .await
        }
        GENERIC_COMMITMENT_TYPE => {
            bail!("Generic AltDA commitments are not supported (type 0x{:02x})", commitment_type);
        }
        _ => {
            bail!("Unknown AltDA commitment type: 0x{:02x}", commitment_type);
        }
    }
}

/// Fetches a Keccak256 commitment only when its preimage is not already in the KV store.
async fn fetch_keccak256_commitment(
    commitment_hash: [u8; 32],
    encoded_commitment: &[u8],
    da_server_url: &str,
    http_client: &reqwest::Client,
    kv: SharedKeyValueStore,
) -> Result<()> {
    let preimage_key = PreimageKey::new_keccak256(commitment_hash).into();

    // Repeated hints for the same commitment are common during witness generation. Avoid
    // another DA server request when the resolved preimage is already available.
    if kv.read().await.get(preimage_key).is_some() {
        info!(
            target: "altda_host",
            "AltDA Keccak256 commitment already cached: 0x{}",
            hex::encode(commitment_hash)
        );
        return Ok(());
    }

    info!(
        target: "altda_host",
        "Fetching AltDA Keccak256 commitment: 0x{}",
        hex::encode(commitment_hash)
    );

    // Fetch batch data from the DA server.
    // URL format matches Go's DAClient.GetInput:
    //   GET {url}/get/0x{hex(commitment.Encode())}
    // where Encode() = [type_byte][commitment_data] = our encoded_commitment
    let url = format!("{}/get/0x{}", da_server_url, hex::encode(encoded_commitment));

    let response = http_client
        .get(&url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch from DA server: {e}"))?;

    ensure!(
        response.status().is_success(),
        "DA server returned error status {} for commitment 0x{}",
        response.status(),
        hex::encode(commitment_hash)
    );

    let batch_data = response
        .bytes()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read DA server response body: {e}"))?;

    info!(
        target: "altda_host",
        "Fetched {} bytes of batch data for AltDA commitment 0x{}",
        batch_data.len(),
        hex::encode(commitment_hash)
    );

    // Only store a successfully fetched response. The client reads this via:
    // oracle.get(PreimageKey::new_keccak256(commitment_hash)).
    kv.write().await.set(preimage_key, batch_data.to_vec())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kona_host::MemoryKeyValueStore;
    use std::{sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::RwLock,
        time::timeout,
    };

    #[tokio::test]
    async fn duplicate_commitment_hint_fetches_from_da_server_once() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            server_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await?;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndata")
                .await?;

            // A second GET would be accepted here. Give the duplicate resolution time to run.
            let second_request = timeout(Duration::from_millis(100), listener.accept()).await;
            anyhow::ensure!(second_request.is_err(), "duplicate commitment caused another GET");

            Ok::<(), anyhow::Error>(())
        });

        let commitment_hash = [7_u8; 32];
        let mut encoded_commitment = vec![KECCAK256_COMMITMENT_TYPE];
        encoded_commitment.extend_from_slice(&commitment_hash);

        let kv: SharedKeyValueStore =
            Arc::new(RwLock::new(MemoryKeyValueStore::new()));
        let http_client = reqwest::Client::new();

        fetch_keccak256_commitment(
            commitment_hash,
            &encoded_commitment,
            &format!("http://{address}"),
            &http_client,
            Arc::clone(&kv),
        )
        .await?;

        // The same hint must be served from KV without contacting the DA server again.
        fetch_keccak256_commitment(
            commitment_hash,
            &encoded_commitment,
            &format!("http://{address}"),
            &http_client,
            Arc::clone(&kv),
        )
        .await?;

        server.await??;

        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            kv.read()
                .await
                .get(PreimageKey::new_keccak256(commitment_hash).into()),
            Some(b"data".to_vec())
        );

        Ok(())
    }
}
