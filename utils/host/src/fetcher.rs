use std::{
    cmp::{min, Ordering},
    env, fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    l1_selection::L1BlockSelectionConfig,
    rpc_types::{OutputResponse, SafeHeadResponse},
};
use alloy_consensus::{BlockHeader, Header};
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{address, keccak256, Address, Bytes, B256, U256, U64};
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use alloy_rlp::Decodable;
use alloy_sol_types::SolValue;
use anyhow::{anyhow, bail, Context, Result};
use futures::{stream, StreamExt};
use kona_genesis::RollupConfig;
use kona_host::single::SingleChainHost;
use kona_protocol::L2BlockInfo;
use kona_registry::L1_CONFIGS;
use op_alloy_consensus::OpBlock;
use op_alloy_network::{primitives::HeaderResponse, BlockResponse, Network, Optimism};
use op_succinct_client_utils::boot::{hash_rollup_config, BootInfoStruct};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::L2Output;

/// L2ToL1MessagePasser predeploy address (OP Stack).
const L2_TO_L1_MESSAGE_PASSER: Address = address!("0x4200000000000000000000000000000000000016");
const ZERO_PROTOCOL_VERSIONS_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// Resolve the L2ToL1MessagePasser storage root from a block.
///
/// Post-Isthmus, the header's `withdrawals_root` field carries this value directly.
/// Before Isthmus, `withdrawals_root` is absent or set to `EMPTY_ROOT_HASH`,
/// so we fall back to `eth_getProof`.
/// Ref: <https://specs.optimism.io/protocol/isthmus/exec-engine.html>
async fn l2_to_l1_message_passer_storage_root(
    provider: &RootProvider<Optimism>,
    header: &Header,
    block_number: u64,
) -> Result<B256> {
    match header.withdrawals_root {
        Some(root) if root != alloy_trie::EMPTY_ROOT_HASH => Ok(root),
        _ => Ok(provider
            .get_proof(L2_TO_L1_MESSAGE_PASSER, Vec::new())
            .block_id(block_number.into())
            .await?
            .storage_hash),
    }
}

/// Environment variable for the number of L1 blocks added to a range proof's L1 head.
const L1_HEAD_BUFFER_ENV: &str = "L1_HEAD_BUFFER";

/// Default for [`L1_HEAD_BUFFER_ENV`], using the batch posting block without extra headroom.
const DEFAULT_L1_HEAD_BUFFER: u64 = 0;

/// Parse [`L1_HEAD_BUFFER_ENV`], defaulting to [`DEFAULT_L1_HEAD_BUFFER`] when unset.
fn l1_head_buffer_from_env() -> Result<u64> {
    match env::var(L1_HEAD_BUFFER_ENV) {
        Ok(raw) => raw.trim().parse::<u64>().map_err(|e| {
            anyhow!(
                "invalid {L1_HEAD_BUFFER_ENV} value {raw:?}: \
                 expected non-negative integer ({e})"
            )
        }),
        Err(env::VarError::NotPresent) => Ok(DEFAULT_L1_HEAD_BUFFER),
        Err(env::VarError::NotUnicode(_)) => {
            bail!("{L1_HEAD_BUFFER_ENV} is set but is not valid UTF-8")
        }
    }
}

/// JSON-RPC "method not found" error code defined by the JSON-RPC 2.0 spec.
const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;

/// Classify a raw JSON-RPC response body from `optimism_safeHeadAtL1Block` as either
/// "SafeDB active", "SafeDB genuinely unavailable", or an unclassified error to propagate.
///
/// See [`OPSuccinctDataFetcher::is_safe_db_activated`] for the caller-visible contract.
fn classify_safe_db_probe_outcome(response: &serde_json::Value) -> Result<bool> {
    if let Some(error) = response.get("error") {
        let code = error.get("code").and_then(|v| v.as_i64());
        let message = error.get("message").and_then(|v| v.as_str()).unwrap_or("Unknown error");

        if code == Some(JSON_RPC_METHOD_NOT_FOUND) {
            return Ok(false);
        }
        // op-node's `disabledSafeDB` returns a generic-code error whose message identifies
        // SafeDB (e.g. "safeDB is not enabled"). Match on the token to cover op-node versions
        // without relying on a code that upstream does not assign.
        if message.to_lowercase().contains("safedb") {
            return Ok(false);
        }
        return Err(anyhow!("Error calling optimism_safeHeadAtL1Block: {message}"));
    }

    let Some(result) = response.get("result") else {
        return Err(anyhow!(
            "Malformed JSON-RPC response for optimism_safeHeadAtL1Block: neither `result` nor `error` present"
        ));
    };

    // "Active" means the node returned a parseable SafeHeadResponse, not merely that a
    // `result` field exists. A malformed / null / empty result is treated as an error so
    // callers do not conclude SafeDB is active on a degraded / mock upstream.
    let _: SafeHeadResponse = serde_json::from_value(result.clone()).with_context(|| {
        "Malformed optimism_safeHeadAtL1Block result: expected SafeHeadResponse".to_string()
    })?;
    Ok(true)
}

fn decode_rollup_config(mut value: Value) -> Result<RollupConfig> {
    if let Some(obj) = value.as_object_mut() {
        obj.entry("protocol_versions_address")
            .or_insert_with(|| Value::String(ZERO_PROTOCOL_VERSIONS_ADDRESS.to_string()));
    }
    serde_json::from_value(value).map_err(Into::into)
}

#[derive(Clone)]
/// The OPSuccinctDataFetcher struct is used to fetch the L2 output data and L2 claim data for a
/// given block number. It is used to generate the boot info for the native host program.
/// FIXME: Add retries for all requests (3 retries).
pub struct OPSuccinctDataFetcher {
    pub rpc_config: RPCConfig,
    pub l1_provider: Arc<RootProvider>,
    pub l2_provider: Arc<RootProvider<Optimism>>,
    pub rollup_config: Option<RollupConfig>,
    pub rollup_config_path: Option<PathBuf>,
    pub l1_config_path: Option<PathBuf>,
    /// Selection of which L1 block to anchor proof generation against. Defaults to
    /// `finalized` with zero confirmations so existing deployments retain byte-identical
    /// behavior.
    pub l1_selection: L1BlockSelectionConfig,
    /// L1 blocks added past the batch posting block when computing a range proof's L1 head.
    /// External aggregation looks back by the same amount from its checkpoint, which keeps
    /// every range L1 head at or below the checkpoint.
    pub l1_head_buffer: u64,
}

impl Default for OPSuccinctDataFetcher {
    fn default() -> Self {
        OPSuccinctDataFetcher::new()
    }
}

#[derive(Debug, Clone)]
pub struct RPCConfig {
    pub l1_rpc: Url,
    pub l1_beacon_rpc: Option<Url>,
    pub l2_rpc: Url,
    // TODO(fakedev9999): Make optional if possible.
    pub l2_node_rpc: Url,
}

/// The mode corresponding to the chain we are fetching data for.
#[derive(Clone, Copy, Debug)]
pub enum RPCMode {
    L1,
    L1Beacon,
    L2,
    L2Node,
}

/// Gets the RPC URLs from environment variables.
///
/// L1_RPC: The L1 RPC URL.
/// L1_BEACON_RPC: The L1 beacon RPC URL.
/// L2_RPC: The L2 RPC URL.
/// L2_NODE_RPC: The L2 node RPC URL.
pub fn get_rpcs_from_env() -> RPCConfig {
    let l1_rpc = env::var("L1_RPC").expect("L1_RPC must be set");
    let maybe_l1_beacon_rpc = env::var("L1_BEACON_RPC").ok();

    // L1_BEACON_RPC is optional. If not set or empty, set to None.
    let l1_beacon_rpc = maybe_l1_beacon_rpc
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Url::parse(s).expect("L1_BEACON_RPC must be a valid URL"));

    let l2_rpc = env::var("L2_RPC").expect("L2_RPC must be set");
    let l2_node_rpc = env::var("L2_NODE_RPC").expect("L2_NODE_RPC must be set");

    RPCConfig {
        l1_rpc: Url::parse(&l1_rpc).expect("L1_RPC must be a valid URL"),
        l1_beacon_rpc,
        l2_rpc: Url::parse(&l2_rpc).expect("L2_RPC must be a valid URL"),
        l2_node_rpc: Url::parse(&l2_node_rpc).expect("L2_NODE_RPC must be a valid URL"),
    }
}

/// The info to fetch for a block.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BlockInfo {
    pub block_number: u64,
    pub transaction_count: u64,
    pub gas_used: u64,
    pub total_l1_fees: u128,
    pub total_tx_fees: u128,
}

/// The fee data for a block.
pub struct FeeData {
    pub block_number: u64,
    pub tx_index: u64,
    pub tx_hash: B256,
    pub l1_gas_cost: U256,
    pub tx_fee: u128,
}

impl OPSuccinctDataFetcher {
    /// Gets the RPC URL's and saves the rollup config for the chain to the rollup config file.
    ///
    /// Reads `L1_BLOCK_TAG` / `L1_CONFIRMATIONS` via
    /// [`L1BlockSelectionConfig::from_env_or_default`] and `L1_HEAD_BUFFER` from the environment
    /// (panics on malformed values, with a message naming the offending env var). Proposer entry
    /// points should call [`L1BlockSelectionConfig::from_env`] and
    /// [`Self::new_with_rollup_config_and_l1_selection`] to surface a clean startup error.
    pub fn new() -> Self {
        Self::new_with_l1_selection(L1BlockSelectionConfig::from_env_or_default())
    }

    /// Construct a fetcher with an explicit L1 selection config, bypassing the env parse.
    /// Intended for tests and override scenarios.
    pub fn new_with_l1_selection(l1_selection: L1BlockSelectionConfig) -> Self {
        let rpc_config = get_rpcs_from_env();

        let l1_provider =
            Arc::new(ProviderBuilder::default().connect_http(rpc_config.l1_rpc.clone()));
        let l2_provider =
            Arc::new(ProviderBuilder::default().connect_http(rpc_config.l2_rpc.clone()));

        OPSuccinctDataFetcher {
            rpc_config,
            l1_provider,
            l2_provider,
            rollup_config: None,
            rollup_config_path: None,
            l1_config_path: None,
            l1_selection,
            l1_head_buffer: l1_head_buffer_from_env().unwrap_or_else(|e| panic!("{e:#}")),
        }
    }

    /// Initialize the fetcher with a rollup config.
    ///
    /// See [`OPSuccinctDataFetcher::new`] for env-parsing behavior.
    pub async fn new_with_rollup_config() -> Result<Self> {
        Self::new_with_rollup_config_and_l1_selection(L1BlockSelectionConfig::from_env_or_default())
            .await
    }

    /// Initialize the fetcher with a rollup config and explicit L1 selection.
    pub async fn new_with_rollup_config_and_l1_selection(
        l1_selection: L1BlockSelectionConfig,
    ) -> Result<Self> {
        let l1_head_buffer = l1_head_buffer_from_env()?;
        let rpc_config = get_rpcs_from_env();

        let l1_provider =
            Arc::new(ProviderBuilder::default().connect_http(rpc_config.l1_rpc.clone()));
        let l2_provider =
            Arc::new(ProviderBuilder::default().connect_http(rpc_config.l2_rpc.clone()));

        let (rollup_config, rollup_config_path) =
            Self::fetch_and_save_rollup_config(&rpc_config).await?;

        // Add warning if the chain is pre-Holocene, as derivation is significantly slower.
        let unix_timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if !rollup_config.is_holocene_active(unix_timestamp) {
            tracing::warn!("Chain is not using Holocene hard fork. This will cause significant performance degradation compared to chains that have activated Holocene.");
        }

        // Fetch and save L1 config based on the rollup config's L1 chain ID
        let l1_config_path = Self::fetch_and_save_l1_config(&rollup_config).await?;

        Ok(OPSuccinctDataFetcher {
            rpc_config,
            l1_provider,
            l2_provider,
            rollup_config: Some(rollup_config),
            rollup_config_path: Some(rollup_config_path),
            l1_config_path: Some(l1_config_path),
            l1_selection,
            l1_head_buffer,
        })
    }

    /// Require SafeDB at startup for a non-default L1 selection.
    ///
    /// Returns an error if SafeDB is unavailable or its probe fails.
    /// Call this from entry points that use the configured L1 selection.
    pub async fn validate_l1_selection(&self) -> Result<()> {
        if self.l1_selection.is_default() {
            return Ok(());
        }

        if !self.is_safe_db_activated().await? {
            bail!(
                "L1_BLOCK_TAG={:?} with L1_CONFIRMATIONS={} requires SafeDB to be activated on \
                 op-node. Either enable SafeDB on the L2 node, or unset L1_BLOCK_TAG and \
                 L1_CONFIRMATIONS to use the default (finalized).",
                self.l1_selection.tag,
                self.l1_selection.confirmations
            );
        }

        Ok(())
    }

    /// Get the highest L2 block that can be proved under the configured L1 selection.
    ///
    /// The default selection uses L2 finalized. Other selections use the L2 safe head at
    /// the selected L1 block and require SafeDB. RPC and SafeDB errors are propagated.
    pub async fn get_max_provable_l2_block_number(&self) -> Result<u64> {
        if self.l1_selection.is_default() {
            return Ok(self.get_l2_header(BlockId::finalized()).await?.number);
        }

        let resolved_l1 = self.resolve_selected_l1_header().await?;
        self.get_l2_safe_head_from_l1_block_number(resolved_l1.number).await
    }

    /// Calculate the L1 head for a proof ending at `l2_end_block`.
    ///
    /// Add the L1 head buffer to the batch posting block, capped at the selected
    /// L1 head. Pass `safe_db_fallback` through to [`Self::get_l1_head`]; propagate errors.
    pub async fn calculate_safe_l1_head(
        &self,
        l2_end_block: u64,
        safe_db_fallback: bool,
    ) -> Result<B256> {
        let (_, l1_head_number) = self.get_l1_head(l2_end_block, safe_db_fallback).await?;

        // Keep optional derivation headroom within the configured L1 selection.
        let l1_head_number = l1_head_number.saturating_add(self.l1_head_buffer);
        let selected_l1 = self.resolve_selected_l1_header().await?;
        let safe_l1_head_number = min(l1_head_number, selected_l1.number);
        Ok(self.get_l1_header(safe_l1_head_number.into()).await?.hash_slow())
    }

    /// Resolve the L1 [`Header`] selected by the configured tag and confirmations.
    ///
    /// For the default selection (`finalized`, 0) this returns the finalized header directly.
    /// For non-default selections it fetches the tag's header, then walks back by
    /// `confirmations` blocks (saturating at 0).
    pub async fn resolve_selected_l1_header(&self) -> Result<Header> {
        let base = self.get_l1_header(self.l1_selection.tag.to_block_id()).await?;
        if self.l1_selection.confirmations == 0 {
            return Ok(base);
        }
        let target_number = base.number.saturating_sub(self.l1_selection.confirmations);
        if target_number == base.number {
            // Only reachable when `base.number == 0` (genesis): `confirmations > 0` here, so
            // `saturating_sub` only fixes back to `base.number` when the base is already 0.
            // For larger over-confirmations (e.g. base=100, confirmations=1_000_000) this branch
            // does not fire and the call below fetches block 0.
            return Ok(base);
        }
        self.get_l1_header(target_number.into()).await
    }

    pub async fn get_l2_chain_id(&self) -> Result<u64> {
        Ok(self.l2_provider.get_chain_id().await?)
    }

    pub async fn get_l2_head(&self) -> Result<Header> {
        let block = self.l2_provider.get_block_by_number(BlockNumberOrTag::Latest).await?;
        if let Some(block) = block {
            Ok(block.header.inner)
        } else {
            bail!("Failed to get L2 head");
        }
    }

    /// Get the aggregate block statistics for a range of blocks exclusive of the start block.
    ///
    /// When proving a range in OP Succinct, we are proving the transition from the block hash
    /// of the start block to the block hash of the end block. This means that we don't expend
    /// resources to "prove" the start block. This is why the start block is not included in the
    /// range for which we fetch block data.
    pub async fn get_l2_block_data_range(&self, start: u64, end: u64) -> Result<Vec<BlockInfo>> {
        use futures::stream::{self, StreamExt};

        let block_data = stream::iter(start + 1..=end)
            .map(|block_number| async move {
                let block =
                    self.l2_provider.get_block_by_number(block_number.into()).await?.unwrap();
                let (total_l1_fees, total_tx_fees) =
                    match self.l2_provider.get_block_receipts(block_number.into()).await {
                        Ok(Some(receipts)) => {
                            let l1_fees: u128 = receipts
                                .iter()
                                .map(|tx| tx.l1_block_info.l1_fee.unwrap_or(0))
                                .sum();
                            let tx_fees: u128 = receipts
                                .iter()
                                .map(|tx| {
                                    tx.inner.effective_gas_price * tx.inner.gas_used as u128 +
                                        tx.l1_block_info.l1_fee.unwrap_or(0)
                                })
                                .sum();
                            (l1_fees, tx_fees)
                        }
                        Ok(None) => {
                            tracing::warn!(
                                block_number,
                                "eth_getBlockReceipts returned None; fee data will be zero"
                            );
                            (0u128, 0u128)
                        }
                        Err(e) => {
                            tracing::warn!(
                                block_number,
                                error = %e,
                                "eth_getBlockReceipts failed; fee data will be zero"
                            );
                            (0u128, 0u128)
                        }
                    };

                Ok(BlockInfo {
                    block_number,
                    transaction_count: block.transactions.len() as u64,
                    gas_used: block.header.gas_used,
                    total_l1_fees,
                    total_tx_fees,
                })
            })
            .buffered(10)
            .collect::<Vec<Result<BlockInfo>>>()
            .await;

        block_data.into_iter().collect()
    }

    pub async fn get_l1_header(&self, block_number: BlockId) -> Result<Header> {
        let block = self.l1_provider.get_block(block_number).await?;

        if let Some(block) = block {
            Ok(block.header.inner)
        } else {
            bail!("Failed to get L1 header for block {block_number}");
        }
    }

    pub async fn get_l2_header(&self, block_number: BlockId) -> Result<Header> {
        let block = self.l2_provider.get_block(block_number).await?;

        if let Some(block) = block {
            Ok(block.header.inner)
        } else {
            bail!("Failed to get L1 header for block {block_number}");
        }
    }

    /// Finds the L1 block at the provided timestamp, bounded above by the configured L1
    /// selection.
    ///
    /// Used by the timestamp-based fallback for `get_l1_head`: once the proposer has decided
    /// which L1 block to anchor to, the fallback search must not return a block past it.
    pub async fn find_l1_block_by_timestamp(&self, target_timestamp: u64) -> Result<(B256, u64)> {
        let upper_bound_block = self.resolve_selected_l1_header().await?.number;
        self.find_block_by_timestamp(&self.l1_provider, target_timestamp, upper_bound_block).await
    }

    /// Finds the L2 block at the provided timestamp.
    ///
    /// Bounded by L2 finalized; this path intentionally does not follow the L1 selection
    /// config because L2 finality is a separate concern.
    pub async fn find_l2_block_by_timestamp(&self, target_timestamp: u64) -> Result<(B256, u64)> {
        let upper_bound_block = self
            .l2_provider
            .get_block(BlockId::finalized())
            .await?
            .ok_or_else(|| anyhow!("Failed to get finalized L2 block for timestamp search bound"))?
            .header()
            .number();
        self.find_block_by_timestamp(&self.l2_provider, target_timestamp, upper_bound_block).await
    }

    /// Finds the block at the provided timestamp, using the provided provider, bounded above
    /// by `upper_bound_block` (inclusive).
    async fn find_block_by_timestamp<N>(
        &self,
        provider: &RootProvider<N>,
        target_timestamp: u64,
        upper_bound_block: u64,
    ) -> Result<(B256, u64)>
    where
        N: Network,
    {
        let mut low = 0;
        let mut high = upper_bound_block;

        while low <= high {
            let mid = (low + high) / 2;
            let block = provider.get_block(mid.into()).await?;
            if let Some(block) = block {
                let block_timestamp = block.header().timestamp();

                match block_timestamp.cmp(&target_timestamp) {
                    Ordering::Equal => {
                        return Ok((block.header().hash().0.into(), block.header().number()));
                    }
                    Ordering::Less => low = mid + 1,
                    Ordering::Greater => high = mid - 1,
                }
            } else {
                bail!("Failed to get block for block {mid}");
            }
        }

        // Return the block hash of the closest block after the target timestamp
        let block = provider.get_block(low.into()).await?;
        if let Some(block) = block {
            Ok((block.header().hash().0.into(), block.header().number()))
        } else {
            bail!("Failed to get block for block {low}");
        }
    }

    /// Get the RPC URL for the given RPC mode.
    pub fn get_rpc_url(&self, rpc_mode: RPCMode) -> Result<&Url> {
        match rpc_mode {
            RPCMode::L1 => Ok(&self.rpc_config.l1_rpc),
            RPCMode::L2 => Ok(&self.rpc_config.l2_rpc),
            RPCMode::L1Beacon => self
                .rpc_config
                .l1_beacon_rpc
                .as_ref()
                .ok_or_else(|| anyhow!("L1 beacon RPC URL is not set")),
            RPCMode::L2Node => Ok(&self.rpc_config.l2_node_rpc),
        }
    }

    /// Load rollup config from cache (`{L2_CONFIG_DIR}/{chain_id}.json`) if available,
    /// otherwise fetch from RPC and cache it. Compares cached vs RPC to detect hardfork
    /// transitions.
    async fn fetch_and_save_rollup_config(
        rpc_config: &RPCConfig,
    ) -> Result<(RollupConfig, PathBuf)> {
        let chain_id_hex: String = Self::fetch_rpc_data(&rpc_config.l2_rpc, "eth_chainId", vec![])
            .await
            .context("Failed to fetch chain ID from L2 RPC — is L2_RPC reachable?")?;
        let chain_id_stripped = chain_id_hex
            .strip_prefix("0x")
            .or_else(|| chain_id_hex.strip_prefix("0X"))
            .unwrap_or(&chain_id_hex);
        let chain_id = u64::from_str_radix(chain_id_stripped, 16).with_context(|| {
            format!("Failed to parse chain ID from eth_chainId response: {chain_id_hex}")
        })?;

        let l2_config_dir = env::var("L2_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("configs/L2"));
        let rollup_config_path = l2_config_dir.join(format!("{chain_id}.json"));

        if rollup_config_path.exists() {
            let file_contents = fs::read_to_string(&rollup_config_path)?;
            match serde_json::from_str::<Value>(&file_contents)
                .map_err(Into::into)
                .and_then(decode_rollup_config)
            {
                Ok(rollup_config) => {
                    if rollup_config.l2_chain_id.id() != chain_id {
                        bail!(
                            "Cached rollup config at {} has chain ID {} but L2 RPC reports {}. \
                             Delete the cached file and restart.",
                            rollup_config_path.display(),
                            rollup_config.l2_chain_id.id(),
                            chain_id
                        );
                    }

                    tracing::info!(
                        chain_id,
                        path = %rollup_config_path.display(),
                        "Loaded rollup config from cached file"
                    );
                    Self::compare_config_with_rpc(&rollup_config, rpc_config).await;
                    return Ok((rollup_config, rollup_config_path));
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %rollup_config_path.display(),
                        "Cached rollup config is corrupted, fetching from RPC"
                    );
                    if let Err(del_err) = fs::remove_file(&rollup_config_path) {
                        tracing::warn!(error = %del_err, "Failed to delete corrupted cache file");
                    }
                }
            }
        }

        // Fetch from RPC (no cache, or corrupted cache was deleted).
        let rollup_config_value: Value =
            Self::fetch_rpc_data(&rpc_config.l2_node_rpc, "optimism_rollupConfig", vec![]).await?;
        let rollup_config = decode_rollup_config(rollup_config_value)?;

        // Validate that the config's chain ID matches what l2_rpc reported. These come from
        // different endpoints (l2_rpc = execution client, l2_node_rpc = op-node), so a mismatch
        // indicates misconfiguration.
        if rollup_config.l2_chain_id.id() != chain_id {
            bail!(
                "Rollup config from op-node has chain ID {} but L2 execution RPC reports {}. \
                 Check that L2_RPC and L2_NODE_RPC point to the same chain.",
                rollup_config.l2_chain_id.id(),
                chain_id
            );
        }

        // SingleChainHost reads this file for witness generation, so write failure is fatal.
        fs::create_dir_all(&l2_config_dir)
            .with_context(|| format!("Failed to create {}", l2_config_dir.display()))?;
        fs::write(&rollup_config_path, serde_json::to_string_pretty(&rollup_config)?)
            .with_context(|| format!("Failed to write {}", rollup_config_path.display()))?;
        tracing::info!(
            chain_id,
            path = %rollup_config_path.display(),
            "Cached rollup config from RPC"
        );

        Ok((rollup_config, rollup_config_path))
    }

    /// Best-effort: compare cached config against node RPC, warn on mismatch (5s timeout).
    /// Intentionally warn-only — mismatches are expected during hardfork transitions and the
    /// on-chain vkey check is the authoritative gate for game creation.
    async fn compare_config_with_rpc(cached: &RollupConfig, rpc_config: &RPCConfig) {
        let rpc_fetch = Self::fetch_rpc_data::<RollupConfig>(
            &rpc_config.l2_node_rpc,
            "optimism_rollupConfig",
            vec![],
        );

        match tokio::time::timeout(Duration::from_secs(5), rpc_fetch).await {
            Ok(Ok(rpc_rollup_config)) => {
                let cached_hash = hash_rollup_config(cached);
                let rpc_hash = hash_rollup_config(&rpc_rollup_config);
                if cached_hash == rpc_hash {
                    tracing::info!("Cached rollup config matches node RPC");
                } else {
                    tracing::warn!(
                        cached_hash = %cached_hash,
                        rpc_hash = %rpc_hash,
                        "Cached rollup config differs from node RPC — \
                         expected during hardfork transitions"
                    );
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "Could not fetch RPC config for comparison");
            }
            Err(_) => {
                tracing::warn!("RPC config comparison timed out (5s)");
            }
        }
    }

    /// Fetch and save the L1 config based on the rollup config's L1 chain ID.
    async fn fetch_and_save_l1_config(rollup_config: &RollupConfig) -> Result<PathBuf> {
        let default_dir = PathBuf::from("configs/L1");
        let l1_config_dir = env::var("L1_CONFIG_DIR").map(PathBuf::from).unwrap_or(default_dir);

        // Check if the L1 config file exists. If it does, return the path to the file.
        let l1_config_path = l1_config_dir.join(format!("{}.json", rollup_config.l1_chain_id));
        if l1_config_path.exists() {
            tracing::info!(
                "L1 config for chain ID {} already exists at {}",
                rollup_config.l1_chain_id,
                l1_config_path.display()
            );

            let file = fs::File::open(&l1_config_path)?;
            let l1_config: Value = serde_json::from_reader(file)?;
            tracing::debug!(
                "Loaded L1 config for chain ID {} from file: {:?}",
                rollup_config.l1_chain_id,
                l1_config
            );

            return Ok(l1_config_path);
        }

        // Lookup the L1 config from the registry.
        let l1_config = L1_CONFIGS.get(&rollup_config.l1_chain_id).ok_or_else(|| {
            anyhow::anyhow!(
                "No built-in L1 config exists for chain ID {}.\n\
                 To proceed, either:\n\
                 • Create a config file at: {}\n\
                 • Or set L1_CONFIG_DIR to the directory containing <chain_id>.json",
                rollup_config.l1_chain_id,
                l1_config_path.display()
            )
        })?;

        tracing::debug!(
            "Fetched L1 config for chain ID {} from registry: {:?}",
            rollup_config.l1_chain_id,
            l1_config
        );

        // Create the L1 config directory if it doesn't exist.
        fs::create_dir_all(&l1_config_dir)
            .with_context(|| format!("creating {}", l1_config_dir.display()))?;

        // Write the L1 config to the file
        let l1_config_str = serde_json::to_string_pretty(l1_config)?;
        fs::write(&l1_config_path, l1_config_str)?;

        tracing::info!(
            "Saved L1 config for chain ID {} to {}",
            rollup_config.l1_chain_id,
            l1_config_path.display()
        );

        Ok(l1_config_path)
    }

    async fn fetch_rpc_data<T>(url: &Url, method: &str, params: Vec<Value>) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let client = reqwest::Client::new();
        let response = client
            .post(url.clone())
            .json(&json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
                "id": 1
            }))
            .send()
            .await?
            .json::<serde_json::Value>()
            .await?;

        // Check for RPC error from the JSON RPC response.
        if let Some(error) = response.get("error") {
            let error_message = error["message"].as_str().unwrap_or("Unknown error");
            return Err(anyhow::anyhow!("Error calling {method}: {error_message}"));
        }

        serde_json::from_value(response["result"].clone()).map_err(Into::into)
    }

    /// Execute a JSON-RPC call and return the raw response body without collapsing
    /// JSON-RPC-level `error` objects into `Err`. HTTP status failures (4xx/5xx) are
    /// surfaced explicitly via [`reqwest::Response::error_for_status`] so callers can
    /// distinguish transport / auth / upstream health failures from protocol errors.
    async fn fetch_rpc_data_raw(
        url: &Url,
        method: &str,
        params: Vec<Value>,
    ) -> Result<serde_json::Value> {
        let client = reqwest::Client::new();
        let response = client
            .post(url.clone())
            .json(&json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
                "id": 1
            }))
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        Ok(response)
    }

    /// Fetch arbitrary data from the RPC.
    pub async fn fetch_rpc_data_with_mode<T>(
        &self,
        rpc_mode: RPCMode,
        method: &str,
        params: Vec<Value>,
    ) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = self.get_rpc_url(rpc_mode)?;
        Self::fetch_rpc_data(url, method, params).await
    }

    /// Get the earliest L1 header in a batch of boot infos.
    pub async fn get_earliest_l1_head_in_batch(
        &self,
        boot_infos: &Vec<BootInfoStruct>,
    ) -> Result<Header> {
        let mut earliest_block_num: u64 = u64::MAX;
        let mut earliest_l1_header: Option<Header> = None;

        for boot_info in boot_infos {
            let l1_block_header = self.get_l1_header(boot_info.l1Head.into()).await?;
            if l1_block_header.number < earliest_block_num {
                earliest_block_num = l1_block_header.number;
                earliest_l1_header = Some(l1_block_header);
            }
        }
        Ok(earliest_l1_header.unwrap())
    }

    /// Get the latest L1 header in a batch of boot infos.
    pub async fn get_latest_l1_head_in_batch(
        &self,
        boot_infos: &Vec<BootInfoStruct>,
    ) -> Result<Header> {
        let mut latest_block_num: u64 = u64::MIN;
        let mut latest_l1_header: Option<Header> = None;

        for boot_info in boot_infos {
            let l1_block_header = self.get_l1_header(boot_info.l1Head.into()).await?;
            if l1_block_header.number > latest_block_num {
                latest_block_num = l1_block_header.number;
                latest_l1_header = Some(l1_block_header);
            }
        }
        if let Some(header) = latest_l1_header {
            Ok(header)
        } else {
            bail!("Failed to get latest L1 header");
        }
    }

    /// Fetch headers for a range of blocks inclusive.
    pub async fn fetch_headers_in_range(&self, start: u64, end: u64) -> Result<Vec<Header>> {
        let block_numbers: Vec<u64> = (start..=end).collect();
        let mut headers = Vec::new();

        // Process blocks in batches of 10, but maintain original order
        let results = stream::iter(block_numbers)
            .map(|block_number| self.get_l1_header(block_number.into()))
            .buffered(10)
            .collect::<Vec<_>>()
            .await;

        for result in results {
            headers.push(result?);
        }

        Ok(headers)
    }

    /// Get the preimages for the headers corresponding to the boot infos. Specifically, fetch the
    /// headers corresponding to the boot infos and the latest L1 head.
    pub async fn get_header_preimages(
        &self,
        boot_infos: &Vec<BootInfoStruct>,
        checkpoint_block_hash: B256,
    ) -> Result<Vec<Header>> {
        // Get the earliest L1 Head from the boot_infos.
        let start_header = self.get_earliest_l1_head_in_batch(boot_infos).await?;

        // Fetch the full header for the latest L1 Head (which is validated on chain).
        let latest_header = self.get_l1_header(checkpoint_block_hash.into()).await?;

        // Create a vector of futures for fetching all headers
        let headers =
            self.fetch_headers_in_range(start_header.number, latest_header.number).await?;

        Ok(headers)
    }

    pub async fn get_l2_output_at_block(&self, block_number: u64) -> Result<OutputResponse> {
        let block_number_hex = format!("0x{block_number:x}");
        let l2_output_data: OutputResponse = self
            .fetch_rpc_data_with_mode(
                RPCMode::L2Node,
                "optimism_outputAtBlock",
                vec![block_number_hex.into()],
            )
            .await?;
        Ok(l2_output_data)
    }

    /// Get the L1 block from which the `l2_end_block` can be derived.
    ///
    /// Use binary search to find the first L1 block with an L2 safe head >= l2_end_block.
    /// Bounded above by the configured L1 selection.
    pub async fn get_safe_l1_block_for_l2_block(&self, l2_end_block: u64) -> Result<(B256, u64)> {
        let latest_l1_header = self.resolve_selected_l1_header().await?;

        // Get the l1 origin of the l2 end block.
        let l2_end_block_hex = format!("0x{l2_end_block:x}");
        let optimism_output_data: OutputResponse = self
            .fetch_rpc_data_with_mode(
                RPCMode::L2Node,
                "optimism_outputAtBlock",
                vec![l2_end_block_hex.into()],
            )
            .await?;

        let l1_origin = optimism_output_data.block_ref.l1_origin;

        // Binary search for the first L1 block with L2 safe head >= l2_end_block.
        let mut low = l1_origin.number;
        let mut high = latest_l1_header.number;
        let mut first_valid = None;

        while low <= high {
            let mid = low + (high - low) / 2;
            let l1_block_number_hex = format!("0x{mid:x}");
            let result: SafeHeadResponse = self
                .fetch_rpc_data_with_mode(
                    RPCMode::L2Node,
                    "optimism_safeHeadAtL1Block",
                    vec![l1_block_number_hex.into()],
                )
                .await?;
            let l2_safe_head = result.safe_head.number;

            if l2_safe_head >= l2_end_block {
                // Found a valid block, save it and keep searching lower.
                first_valid = Some((result.l1_block.hash, result.l1_block.number));
                high = mid - 1;
            } else {
                // Need to search higher
                low = mid + 1;
            }
        }

        first_valid.ok_or_else(|| {
            anyhow::anyhow!(
                "Could not find an L1 block with an L2 safe head greater than the L2 end block."
            )
        })
    }

    /// If the safeDB is activated, use it to fetch the L1 block where the batch including the data
    /// for the end L2 block was posted. If the safeDB is not activated:
    ///   - If `safe_db_fallback` is `true`, estimate the L1 head based on the L2 block timestamp.
    ///   - Else, return an error.
    ///
    /// The timestamp-based fallback caps at the configured L1 selection rather than
    /// `finalized` directly. For the default selection (`finalized`, 0) this is identical to
    /// the historical behavior; for non-default selections it follows the operator's choice.
    pub async fn get_l1_head(
        &self,
        l2_end_block: u64,
        safe_db_fallback: bool,
    ) -> Result<(B256, u64)> {
        if self.rollup_config.is_none() {
            return Err(anyhow::anyhow!("Rollup config not loaded."));
        }

        match self.get_safe_l1_block_for_l2_block(l2_end_block).await {
            Ok(safe_head) => Ok(safe_head),
            Err(e) => {
                if safe_db_fallback {
                    tracing::warn!("SafeDB not activated - falling back to timestamp-based L1 head estimation. WARNING: This fallback method is more expensive and less reliable. Derivation may fail if the L2 block batch is posted after our estimated L1 head. Enable SafeDB on op-node to fix this.");
                    // Fallback: estimate L1 block based on timestamp
                    let max_batch_post_delay_minutes = 40;
                    let l2_block_timestamp =
                        self.get_l2_header(l2_end_block.into()).await?.timestamp;
                    let upper_bound_timestamp = self.resolve_selected_l1_header().await?.timestamp;

                    let target_timestamp = min(
                        l2_block_timestamp + (max_batch_post_delay_minutes * 60),
                        upper_bound_timestamp,
                    );
                    self.find_l1_block_by_timestamp(target_timestamp).await
                } else {
                    Err(anyhow::anyhow!(
                        "SafeDB is not activated on your op-node and the `SAFE_DB_FALLBACK` flag is set to false. Please enable the safeDB on your op-node to fix this, or set `SAFE_DB_FALLBACK` flag to true, which will be more expensive: {}",
                        e
                    ))
                }
            }
        }
    }

    // Source from: https://github.com/anton-rs/kona/blob/85b1c88b44e5f54edfc92c781a313717bad5dfc7/crates/derive-alloy/src/alloy_providers.rs#L225.
    pub async fn get_l2_block_by_number(&self, block_number: u64) -> Result<OpBlock> {
        let raw_block: Bytes = self
            .l2_provider
            .raw_request("debug_getRawBlock".into(), [U64::from(block_number)])
            .await?;
        let block = OpBlock::decode(&mut raw_block.as_ref()).map_err(|e| anyhow::anyhow!(e))?;
        Ok(block)
    }

    pub async fn l2_block_info_by_number(&self, block_number: u64) -> Result<L2BlockInfo> {
        // If the rollup config is not already loaded, fetch and save it.
        if self.rollup_config.is_none() {
            return Err(anyhow::anyhow!("Rollup config not loaded."));
        }
        let genesis = self.rollup_config.as_ref().unwrap().genesis;
        let block = self.get_l2_block_by_number(block_number).await?;
        Ok(L2BlockInfo::from_block_and_genesis(&block, &genesis)?)
    }

    /// Get the L2 safe head corresponding to the L1 block number using optimism_safeHeadAtL1Block.
    pub async fn get_l2_safe_head_from_l1_block_number(&self, l1_block_number: u64) -> Result<u64> {
        let l1_block_number_hex = format!("0x{l1_block_number:x}");
        let result: SafeHeadResponse = self
            .fetch_rpc_data_with_mode(
                RPCMode::L2Node,
                "optimism_safeHeadAtL1Block",
                vec![l1_block_number_hex.into()],
            )
            .await?;
        Ok(result.safe_head.number)
    }

    /// Check if the safeDB is activated on the L2 node.
    ///
    /// Probes `optimism_safeHeadAtL1Block` and classifies the outcome into three buckets:
    /// - `Ok(true)` if the node returns a parseable [`SafeHeadResponse`].
    /// - `Ok(false)` only if the node explicitly reports that SafeDB is unavailable — either the
    ///   JSON-RPC method is unknown (`-32601`) or the error message mentions SafeDB (covering
    ///   op-node's `disabledSafeDB` path, which returns messages like `"safeDB is not enabled"`).
    /// - `Err(..)` for transport, HTTP (5xx / auth), deserialization, and any other RPC error, so
    ///   callers that reclassified those as "SafeDB inactive" (e.g. startup validation) now surface
    ///   the real failure instead.
    pub async fn is_safe_db_activated(&self) -> Result<bool> {
        let finalized_l1_header = self.get_l1_header(BlockId::finalized()).await?;
        let l1_block_number_hex = format!("0x{:x}", finalized_l1_header.number);
        let url = self.get_rpc_url(RPCMode::L2Node)?;
        let response = Self::fetch_rpc_data_raw(
            url,
            "optimism_safeHeadAtL1Block",
            vec![l1_block_number_hex.into()],
        )
        .await?;
        classify_safe_db_probe_outcome(&response)
    }

    /// Calculate an L2 output root using the execution RPC used for witness generation.
    ///
    /// Historical pre-Isthmus blocks need account proofs from this RPC, which can retain
    /// more history than the execution node behind the rollup RPC.
    pub async fn get_l2_output_root(&self, block_number: u64) -> Result<B256> {
        let output = self.get_l2_execution_output(block_number).await?;
        Ok(keccak256(output.abi_encode()))
    }

    async fn get_l2_execution_output(&self, block_number: u64) -> Result<L2Output> {
        let block = self
            .l2_provider
            .get_block_by_number(block_number.into())
            .await?
            .ok_or_else(|| anyhow!("Block not found for block number {block_number}"))?;
        let storage_root = l2_to_l1_message_passer_storage_root(
            self.l2_provider.as_ref(),
            &block.header.inner,
            block_number,
        )
        .await?;
        Ok(L2Output {
            zero: 0,
            l2_state_root: block.header.state_root.0.into(),
            l2_storage_hash: storage_root.0.into(),
            l2_claim_hash: block.header.hash.0.into(),
        })
    }

    /// Get the L2 output data for a given block number and save the boot info to a file in the data
    /// directory with block_number. Return the arguments to be passed to the native host for
    /// datagen.
    pub async fn get_host_args(
        &self,
        l2_start_block: u64,
        l2_end_block: u64,
        l1_head_hash: B256,
    ) -> Result<SingleChainHost> {
        let Some(rollup_config) = &self.rollup_config else {
            return Err(anyhow::anyhow!("Rollup config not loaded."));
        };

        if l2_start_block >= l2_end_block {
            return Err(anyhow::anyhow!(
                "L2 start block is greater than or equal to L2 end block. Start: {}, End: {}",
                l2_start_block,
                l2_end_block
            ));
        }

        let agreed_output = self.get_l2_execution_output(l2_start_block).await?;
        let agreed_l2_head_hash = agreed_output.l2_claim_hash;
        let agreed_l2_output_root = keccak256(agreed_output.abi_encode());
        let claimed_l2_output_root = self.get_l2_output_root(l2_end_block).await?;

        let l1_beacon_address = self
            .rpc_config
            .l1_beacon_rpc
            .as_ref()
            .map(|addr| addr.as_str().trim_end_matches('/').to_string());

        Ok(SingleChainHost {
            l1_head: l1_head_hash,
            agreed_l2_output_root,
            agreed_l2_head_hash,
            claimed_l2_output_root,
            claimed_l2_block_number: l2_end_block,
            l2_chain_id: Some(rollup_config.l2_chain_id.id()),
            // Trim the trailing slash to avoid double slashes in the URL.
            l2_node_address: Some(
                self.rpc_config.l2_rpc.as_str().trim_end_matches('/').to_string(),
            ),
            l1_node_address: Some(
                self.rpc_config.l1_rpc.as_str().trim_end_matches('/').to_string(),
            ),
            l1_beacon_address,
            data_dir: None, // Use in-memory key-value store.
            // Irrelevant with an in-memory KV store (no on-disk preimage data).
            data_format: kona_host::DataFormat::default(),
            native: false,
            server: true,
            rollup_config_path: self.rollup_config_path.clone(),
            l1_config_path: self.l1_config_path.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        task::JoinHandle,
    };

    use crate::{
        block_range::{get_rolling_block_range, get_validated_block_range},
        l1_selection::L1BlockTag,
    };

    struct TestRpc {
        fetcher: OPSuccinctDataFetcher,
        calls: Arc<AtomicUsize>,
        server: JoinHandle<()>,
    }

    impl Drop for TestRpc {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl TestRpc {
        async fn new(
            selection: L1BlockSelectionConfig,
            respond: impl Fn(&str, &Value) -> Value + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let rpc_config = RPCConfig {
                l1_rpc: format!("{base}/l1").parse().unwrap(),
                l2_rpc: format!("{base}/l2").parse().unwrap(),
                l2_node_rpc: format!("{base}/node").parse().unwrap(),
                l1_beacon_rpc: None,
            };
            let fetcher = OPSuccinctDataFetcher {
                l1_provider: Arc::new(
                    ProviderBuilder::default().connect_http(rpc_config.l1_rpc.clone()),
                ),
                l2_provider: Arc::new(
                    ProviderBuilder::default().connect_http(rpc_config.l2_rpc.clone()),
                ),
                rpc_config,
                rollup_config: Some(RollupConfig::default()),
                rollup_config_path: None,
                l1_config_path: None,
                l1_selection: selection,
                l1_head_buffer: DEFAULT_L1_HEAD_BUFFER,
            };
            let calls = Arc::new(AtomicUsize::new(0));
            let server_calls = calls.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut request_line = String::new();
                    assert!(reader.read_line(&mut request_line).await.unwrap() > 0);
                    let path = request_line.split_whitespace().nth(1).unwrap();
                    let mut content_length = None;
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).await.unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = Some(value.trim().parse::<usize>().unwrap());
                            }
                        }
                    }
                    let mut body = vec![0; content_length.unwrap()];
                    reader.read_exact(&mut body).await.unwrap();
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    server_calls.fetch_add(1, AtomicOrdering::Relaxed);
                    let mut response = respond(path, &request);
                    response["id"] = request["id"].clone();
                    response["jsonrpc"] = json!("2.0");
                    let body = response.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(), body
                    );
                    reader.get_mut().write_all(response.as_bytes()).await.unwrap();
                }
            });
            Self { fetcher, calls, server }
        }
    }

    fn block_response(number: u64) -> Value {
        let header = Header { number, ..Default::default() };
        let mut block = serde_json::to_value(&header).unwrap();
        block["hash"] = json!(header.hash_slow());
        block["transactions"] = json!([]);
        block["uncles"] = json!([]);
        json!({ "result": block })
    }

    fn safe_head_response(l1: u64, l2: u64) -> Value {
        json!({ "result": {
            "l1Block": { "hash": B256::ZERO, "number": l1 },
            "safeHead": { "hash": B256::ZERO, "number": l2 },
        } })
    }

    #[tokio::test]
    async fn execution_output_roots_reuse_host_calculation_without_rollup_rpc() {
        for withdrawals_root in [Some(alloy_trie::EMPTY_ROOT_HASH), Some(B256::repeat_byte(3))] {
            let storage_root = B256::repeat_byte(3);
            let rpc = TestRpc::new(L1BlockSelectionConfig::default(), move |path, request| {
                assert_eq!(path, "/l2", "Output roots must use the witness execution RPC");
                match request["method"].as_str().unwrap() {
                    "eth_getBlockByNumber" => {
                        let number = u64::from_str_radix(
                            request["params"][0].as_str().unwrap().trim_start_matches("0x"),
                            16,
                        )
                        .unwrap();
                        let header = Header {
                            number,
                            state_root: B256::repeat_byte(number as u8),
                            withdrawals_root,
                            ..Default::default()
                        };
                        let mut block = serde_json::to_value(&header).unwrap();
                        block["hash"] = json!(header.hash_slow());
                        block["transactions"] = json!([]);
                        block["uncles"] = json!([]);
                        json!({"result": block})
                    }
                    "eth_getProof" => {
                        assert_eq!(withdrawals_root, Some(alloy_trie::EMPTY_ROOT_HASH));
                        assert_eq!(request["params"][0], json!(L2_TO_L1_MESSAGE_PASSER));
                        assert_eq!(request["params"][1], json!([]));
                        assert!([json!("0x1"), json!("0x6")].contains(&request["params"][2]));
                        json!({"result": {
                            "address": L2_TO_L1_MESSAGE_PASSER,
                            "accountProof": [],
                            "balance": "0x0",
                            "codeHash": B256::ZERO,
                            "nonce": "0x0",
                            "storageHash": storage_root,
                            "storageProof": [],
                        }})
                    }
                    other => panic!("Unexpected execution RPC method: {other}"),
                }
            })
            .await;
            let args = rpc.fetcher.get_host_args(1, 6, B256::ZERO).await.unwrap();
            assert_ne!(args.agreed_l2_output_root, args.claimed_l2_output_root);
            assert_eq!(
                rpc.fetcher.get_l2_output_root(1).await.unwrap(),
                args.agreed_l2_output_root
            );
            assert_eq!(
                rpc.fetcher.get_l2_output_root(6).await.unwrap(),
                args.claimed_l2_output_root
            );
            let expected_calls =
                if withdrawals_root == Some(alloy_trie::EMPTY_ROOT_HASH) { 8 } else { 4 };
            assert_eq!(rpc.calls.load(AtomicOrdering::Relaxed), expected_calls);
        }
    }

    #[tokio::test]
    async fn default_ranges_only_query_l2_finalized() {
        let rpc = TestRpc::new(L1BlockSelectionConfig::default(), |path, request| {
            assert_eq!(path, "/l2");
            assert_eq!(request["method"], "eth_getBlockByNumber");
            assert_eq!(request["params"], json!(["finalized", false]));
            block_response(700)
        })
        .await;

        rpc.fetcher.validate_l1_selection().await.unwrap();
        assert_eq!(rpc.calls.load(AtomicOrdering::Relaxed), 0);
        assert_eq!(
            get_validated_block_range(&rpc.fetcher, None, None, 10).await.unwrap(),
            (690, 700)
        );
        assert_eq!(rpc.calls.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(get_rolling_block_range(&rpc.fetcher, 10).await.unwrap(), (690, 700));
        assert_eq!(rpc.calls.load(AtomicOrdering::Relaxed), 2);
        assert!(get_validated_block_range(&rpc.fetcher, Some(690), Some(701), 10)
            .await
            .unwrap_err()
            .to_string()
            .contains("max provable L2 block (700)"));
        assert!(get_validated_block_range(&rpc.fetcher, Some(700), Some(700), 10).await.is_err());
        assert!(get_rolling_block_range(&rpc.fetcher, 701).await.is_err());
    }

    #[tokio::test]
    async fn non_default_ranges_use_the_confirmed_l1_safe_head() {
        for tag in [L1BlockTag::Finalized, L1BlockTag::Safe, L1BlockTag::Latest] {
            let rpc =
                TestRpc::new(L1BlockSelectionConfig { tag, confirmations: 10 }, |path, request| {
                    match path {
                        "/l1" => {
                            assert_eq!(request["method"], "eth_getBlockByNumber");
                            match request["params"][0].as_str().unwrap() {
                                "finalized" | "safe" | "latest" => block_response(120),
                                "0x6e" => block_response(110),
                                other => panic!("Unexpected L1 block: {other}"),
                            }
                        }
                        "/node" => {
                            assert_eq!(request["method"], "optimism_safeHeadAtL1Block");
                            assert_eq!(request["params"], json!(["0x6e"]));
                            safe_head_response(110, 500)
                        }
                        other => panic!("Unexpected RPC path: {other}"),
                    }
                })
                .await;
            assert_eq!(
                get_validated_block_range(&rpc.fetcher, None, None, 10).await.unwrap(),
                (490, 500)
            );
            assert_eq!(get_rolling_block_range(&rpc.fetcher, 10).await.unwrap(), (490, 500));
        }
    }

    #[tokio::test]
    async fn startup_validation_requires_safedb_and_propagates_rpc_errors() {
        for (response, expected_error) in [
            (safe_head_response(100, 50), None),
            (
                json!({ "error": { "code": -32601, "message": "method not found" } }),
                Some("requires SafeDB"),
            ),
            (
                json!({ "error": { "code": -32000, "message": "unauthorized" } }),
                Some("unauthorized"),
            ),
            (json!({ "result": null }), Some("Malformed")),
        ] {
            let rpc = TestRpc::new(
                L1BlockSelectionConfig { tag: L1BlockTag::Safe, confirmations: 0 },
                move |path, request| match path {
                    "/l1" => block_response(100),
                    "/node" => {
                        assert_eq!(request["method"], "optimism_safeHeadAtL1Block");
                        response.clone()
                    }
                    other => panic!("Unexpected RPC path: {other}"),
                },
            )
            .await;
            let result = rpc.fetcher.validate_l1_selection().await;
            match expected_error {
                Some(message) => assert!(result.unwrap_err().to_string().contains(message)),
                None => result.unwrap(),
            }
        }
    }

    #[tokio::test]
    async fn safe_l1_head_preserves_the_buffer_and_selection_cap() {
        for (selection, buffer, posting_block, expected_head) in [
            (L1BlockSelectionConfig::default(), None, 70, 70),
            (L1BlockSelectionConfig::default(), Some(20), 70, 90),
            (L1BlockSelectionConfig::default(), Some(20), 90, 100),
            (
                L1BlockSelectionConfig { tag: L1BlockTag::Latest, confirmations: 10 },
                Some(20),
                125,
                130,
            ),
            (L1BlockSelectionConfig::default(), Some(0), 70, 70),
        ] {
            let mut rpc = TestRpc::new(selection, move |path, request| {
                match (path, request["method"].as_str().unwrap()) {
                    ("/l1", "eth_getBlockByNumber") => {
                        let block = match request["params"][0].as_str().unwrap() {
                            "finalized" => 100,
                            "latest" => 140,
                            number => {
                                u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap()
                            }
                        };
                        block_response(block)
                    }
                    ("/node", "optimism_outputAtBlock") => {
                        let mut block_ref = L2BlockInfo::default();
                        block_ref.l1_origin.number = 10;
                        json!({ "result": OutputResponse {
                            version: B256::ZERO,
                            output_root: B256::ZERO,
                            block_ref,
                            withdrawal_storage_root: B256::ZERO,
                            state_root: B256::ZERO,
                            sync_status: kona_protocol::SyncStatus {
                                current_l1: Default::default(),
                                current_l1_finalized: Default::default(),
                                head_l1: Default::default(),
                                safe_l1: Default::default(),
                                finalized_l1: Default::default(),
                                unsafe_l2: Default::default(),
                                safe_l2: Default::default(),
                                finalized_l2: Default::default(),
                                local_safe_l2: Default::default(),
                            },
                        } })
                    }
                    ("/node", "optimism_safeHeadAtL1Block") => {
                        let block = u64::from_str_radix(
                            request["params"][0].as_str().unwrap().trim_start_matches("0x"),
                            16,
                        )
                        .unwrap();
                        safe_head_response(block, if block >= posting_block { 50 } else { 49 })
                    }
                    other => panic!("Unexpected RPC request: {other:?}"),
                }
            })
            .await;
            if let Some(buffer) = buffer {
                rpc.fetcher.l1_head_buffer = buffer;
            }
            assert_eq!(
                rpc.fetcher.calculate_safe_l1_head(50, false).await.unwrap(),
                Header { number: expected_head, ..Default::default() }.hash_slow()
            );
        }
    }

    #[test]
    fn l1_head_buffer_from_env_parses_and_defaults() {
        // Only this test sets `L1_HEAD_BUFFER`, so no env lock is needed.
        std::env::remove_var(L1_HEAD_BUFFER_ENV);
        assert_eq!(l1_head_buffer_from_env().unwrap(), 0);
        std::env::set_var(L1_HEAD_BUFFER_ENV, " 0 ");
        assert_eq!(l1_head_buffer_from_env().unwrap(), 0);
        std::env::set_var(L1_HEAD_BUFFER_ENV, " 20 ");
        assert_eq!(l1_head_buffer_from_env().unwrap(), 20);
        for raw in ["-1", "abc", ""] {
            std::env::set_var(L1_HEAD_BUFFER_ENV, raw);
            let err = l1_head_buffer_from_env().unwrap_err().to_string();
            assert!(err.contains(L1_HEAD_BUFFER_ENV), "{err}");
        }
        std::env::remove_var(L1_HEAD_BUFFER_ENV);
    }

    fn test_rollup_config(chain_id: u64) -> RollupConfig {
        RollupConfig { l2_chain_id: chain_id.into(), ..Default::default() }
    }

    #[test]
    fn config_hash_survives_round_trip() {
        let dir = TempDir::new().unwrap();
        let config = test_rollup_config(42220);
        let hash_before = hash_rollup_config(&config);

        let path = dir.path().join("42220.json");
        fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let loaded = decode_rollup_config(
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
        )
        .unwrap();

        assert_eq!(hash_before, hash_rollup_config(&loaded));
    }

    #[test]
    fn rollup_config_accepts_missing_protocol_versions_address() {
        let config = test_rollup_config(42220);
        let mut value = serde_json::to_value(&config).unwrap();
        value.as_object_mut().unwrap().remove("protocol_versions_address");

        let loaded = decode_rollup_config(value).unwrap();

        assert_eq!(loaded.l2_chain_id, config.l2_chain_id);
    }

    #[test]
    fn different_configs_produce_different_hashes() {
        let config_a = test_rollup_config(42220);
        let mut config_b = test_rollup_config(42220);
        config_b.block_time = config_a.block_time + 1;

        assert_ne!(hash_rollup_config(&config_a), hash_rollup_config(&config_b));
    }

    #[test]
    fn safe_db_classifier_active_on_parseable_result() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "l1Block": {
                    "hash": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "number": 100,
                },
                "safeHead": {
                    "hash": "0x0000000000000000000000000000000000000000000000000000000000000002",
                    "number": 42,
                },
            },
        });
        assert!(classify_safe_db_probe_outcome(&response).unwrap());
    }

    #[test]
    fn safe_db_classifier_inactive_on_method_not_found() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32601, "message": "the method optimism_safeHeadAtL1Block does not exist" },
        });
        assert!(!classify_safe_db_probe_outcome(&response).unwrap());
    }

    #[test]
    fn safe_db_classifier_inactive_on_disabled_safedb_message() {
        // op-node `disabledSafeDB` returns a generic-code error with a SafeDB-specific message.
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32000, "message": "safeDB is not enabled" },
        });
        assert!(!classify_safe_db_probe_outcome(&response).unwrap());
    }

    #[test]
    fn safe_db_classifier_errs_on_unrelated_rpc_error() {
        // Transport / auth / upstream health failures must not be collapsed into SafeDB-off.
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32000, "message": "unauthorized" },
        });
        let err = classify_safe_db_probe_outcome(&response).unwrap_err();
        assert!(err.to_string().contains("unauthorized"), "error = {err}");
    }

    #[test]
    fn safe_db_classifier_errs_on_malformed_response() {
        let response = json!({ "jsonrpc": "2.0", "id": 1 });
        assert!(classify_safe_db_probe_outcome(&response).is_err());
    }

    #[test]
    fn safe_db_classifier_errs_on_malformed_result_shape() {
        // A `null` or empty `result` must not be misread as "SafeDB active".
        let response = json!({ "jsonrpc": "2.0", "id": 1, "result": null });
        assert!(classify_safe_db_probe_outcome(&response).is_err());

        let response = json!({ "jsonrpc": "2.0", "id": 1, "result": {} });
        assert!(classify_safe_db_probe_outcome(&response).is_err());
    }
}
