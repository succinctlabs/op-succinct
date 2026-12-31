//! [`HintHandler`] for the [`AltDAChainHost`].
//!
//! Routes standard kona hints to [`SingleChainHintHandler`] and handles `altda-commitment`
//! hints by fetching batch data from the DA server and storing it in the preimage oracle.

use std::fmt;

use alloy_primitives::{hex, keccak256, Bytes};
use anyhow::{bail, ensure, Result};
use async_trait::async_trait;
use kona_host::{
    single::SingleChainHintHandler, HintHandler, OnlineHostBackendCfg, SharedKeyValueStore,
};
use kona_preimage::PreimageKey;
use kona_proof::Hint;
use moka::future::Cache;
use op_succinct_altda_client_utils::data_source::{
    GENERIC_COMMITMENT_TYPE, KECCAK256_COMMITMENT_TYPE,
};
use tracing::info;

use crate::cfg::{AltDAChainHost, AltDAChainProviders, AltDAExtendedHintType};

/// Verified Keccak256 batches shared by the witnesses of one AltDA host.
#[derive(Clone)]
pub struct BatchCache {
    entries: Cache<[u8; 32], Bytes>,
}

impl Default for BatchCache {
    fn default() -> Self {
        // Budget 128 MiB per host. Charge at least 4 KiB to bound the number of small entries.
        let entries = Cache::builder()
            .max_capacity(128 * 1024 * 1024)
            .weigher(|_, batch: &Bytes| u32::try_from(batch.len()).unwrap_or(u32::MAX).max(4096))
            .build();
        Self { entries }
    }
}

impl fmt::Debug for BatchCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchCache").field("weighted_size", &self.entries.weighted_size()).finish()
    }
}

/// The [`HintHandler`] for the [`AltDAChainHost`].
///
/// Routes hints based on their type:
/// - Standard kona hints (`L1BlockHeader`, `L1Transactions`, etc.) are delegated to
///   [`SingleChainHintHandler`].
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
                fetch_altda_commitment(&hint, providers, &cfg.batch_cache, kv).await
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
    cache: &BatchCache,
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

            let mut commitment_hash = [0_u8; 32];
            commitment_hash.copy_from_slice(commitment_data);

            fetch_keccak256_commitment(
                commitment_hash,
                cache,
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
    cache: &BatchCache,
    da_server_url: &str,
    http_client: &reqwest::Client,
    kv: SharedKeyValueStore,
) -> Result<()> {
    let preimage_key = PreimageKey::new_keccak256(commitment_hash).into();
    // A retained hint can replay even after the shared cache evicts this batch.
    if kv.read().await.get(preimage_key).is_some() {
        return Ok(());
    }

    // Coalesce concurrent misses on the full hash. Kona's local preimage key keeps only 31 bytes.
    let batch = cache
        .entries
        .try_get_with(commitment_hash, download_batch(commitment_hash, da_server_url, http_client))
        .await
        .map_err(|err| anyhow::anyhow!(err))?;

    // The oracle reads from this witness's own KV even on a shared cache hit.
    kv.write().await.set(preimage_key, batch.to_vec())?;
    Ok(())
}

async fn download_batch(
    commitment_hash: [u8; 32],
    da_server_url: &str,
    http_client: &reqwest::Client,
) -> Result<Bytes> {
    info!(
        target: "altda_host",
        "Fetching AltDA Keccak256 commitment: 0x{}",
        hex::encode(commitment_hash)
    );

    // The DA server expects the type byte followed by the full hash.
    let url = format!(
        "{da_server_url}/get/0x{KECCAK256_COMMITMENT_TYPE:02x}{}",
        hex::encode(commitment_hash)
    );

    let response = http_client
        .get(&url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch from DA server: {}", e.without_url()))?;

    ensure!(
        response.status().is_success(),
        "DA server returned error status {} for commitment 0x{}",
        response.status(),
        hex::encode(commitment_hash)
    );

    let batch_data = response.bytes().await.map_err(|e| {
        anyhow::anyhow!("Failed to read DA server response body: {}", e.without_url())
    })?;

    ensure!(
        keccak256(&batch_data).0 == commitment_hash,
        "DA server returned data that does not match commitment 0x{}",
        hex::encode(commitment_hash)
    );

    info!(
        target: "altda_host",
        "Fetched {} bytes of batch data for AltDA commitment 0x{}",
        batch_data.len(),
        hex::encode(commitment_hash)
    );

    Ok(batch_data.into())
}

#[cfg(test)]
mod tests;
