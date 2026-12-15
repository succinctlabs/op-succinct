use std::{
    collections::HashMap, future::Future, ops::Range, str::FromStr, sync::Arc, time::Duration,
};

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::{network::ReceiptResponse, Provider};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures_util::{stream, StreamExt, TryStreamExt};
use op_succinct_client_utils::boot::{hash_rollup_config, BootInfoStruct};
use op_succinct_elfs::AGGREGATION_ELF;
use op_succinct_host_utils::{
    fetcher::OPSuccinctDataFetcher,
    host::OPSuccinctHost,
    metrics::MetricsGauge,
    network::{build_network_prover, determine_network_mode, get_network_signer},
    DisputeGameFactory::DisputeGameFactoryInstance as DisputeGameFactoryContract,
    OPSuccinctL2OutputOracle::OPSuccinctL2OutputOracleInstance as OPSuccinctL2OOContract,
};
use op_succinct_proof_utils::{
    cluster_poll_proof, cluster_setup_keys, get_range_elf_embedded, is_cluster_mode,
    reconstruct_proof_request, ClusterProofConfig, ClusterProofHandle, ClusterProofHandleJson,
};
use op_succinct_signer_utils::SignerLock;
use sp1_sdk::{
    network::{
        proto::{
            types::{ExecutionStatus, FulfillmentStatus},
            GetProofRequestStatusResponse,
        },
        NetworkMode,
    },
    Elf, HashableKey, NetworkProver, Prover, ProvingKey, SP1Proof, SP1ProofWithPublicValues,
};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::{
    db::{DriverDBClient, OPSuccinctRequest, RequestMode, RequestStatus, RequestType},
    find_gaps, get_latest_proposed_block_number, get_ranges_to_prove_by_blocks,
    get_ranges_to_prove_by_gas, CommitmentConfig, ContractConfig, OPSuccinctProofRequester,
    ProgramConfig, RequestExecutionStatistics, RequesterConfig, ValidityGauge,
};

/// Number of consecutive poll failures before a cluster proof is marked as permanently failed.
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 3;

/// Maximum number of legacy completed ranges hydrated in one proposer loop.
const RANGE_METADATA_HYDRATION_LIMIT: i64 = 100;

fn auction_timed_out(request_type: RequestType, status: i32, now: u64, deadline: u64) -> bool {
    // The coordinator owns the auction lifecycle of external aggregation requests.
    !(cfg!(feature = "agglayer") && request_type == RequestType::Aggregation) &&
        status == FulfillmentStatus::Requested as i32 &&
        now > deadline
}

#[cfg(feature = "agglayer")]
pub(crate) struct ExternalAggregationRequest {
    pub last_proven_block: u64,
    pub requested_end_block: u64,
    pub l1_block_number: u64,
    pub l1_block_hash: B256,
}

#[cfg(feature = "agglayer")]
pub(crate) struct ExternalAggregationResult {
    pub last_proven_block: u64,
    pub end_block: u64,
    pub proof_request_id: B256,
}

#[cfg(feature = "agglayer")]
pub(crate) enum ExternalAggregationError {
    InvalidArgument(String),
    NotFound(String),
    ResourceExhausted(String),
    Internal(String),
}

#[cfg(feature = "agglayer")]
impl ExternalAggregationError {
    fn internal(context: &str, error: impl std::fmt::Display) -> Self {
        Self::Internal(format!("{context}: {error}"))
    }
}

#[cfg(feature = "agglayer")]
pub(crate) async fn external_proof_request_id(
    db: &DriverDBClient,
    row_id: i64,
    mock: bool,
) -> std::result::Result<B256, ExternalAggregationError> {
    let stored = db.fetch_request(row_id).await.map_err(|error| {
        ExternalAggregationError::internal("Failed to read proof request", error)
    })?;
    if stored.status == RequestStatus::Unrequested {
        db.update_request_status(row_id, RequestStatus::Cancelled).await.map_err(|error| {
            ExternalAggregationError::internal("Failed to cancel request without capacity", error)
        })?;
        return Err(ExternalAggregationError::ResourceExhausted(
            "Proof capacity is full; retry after an active request completes".into(),
        ));
    }
    if mock && stored.status == RequestStatus::Complete {
        return Ok(B256::left_padding_from(&row_id.to_be_bytes()));
    }
    let id = stored.proof_request_id.as_deref().ok_or_else(|| {
        ExternalAggregationError::Internal("Request ended without a proof ID".into())
    })?;
    B256::try_from(id)
        .map_err(|error| ExternalAggregationError::internal("Invalid stored proof ID", error))
}

#[cfg(feature = "agglayer")]
fn checked_external_block_number(
    value: u64,
    field: &str,
) -> std::result::Result<i64, ExternalAggregationError> {
    i64::try_from(value).map_err(|_| {
        ExternalAggregationError::InvalidArgument(format!("{field} exceeds the supported range"))
    })
}

#[cfg(feature = "agglayer")]
fn validate_external_prover_mode(is_cluster: bool) -> Result<()> {
    anyhow::ensure!(
        !is_cluster,
        "The agglayer API requires network proof IDs; SP1_PROVER=cluster is not supported"
    );
    Ok(())
}

#[cfg(feature = "agglayer")]
fn validate_checkpoint_hash(
    requested: B256,
    canonical: B256,
) -> std::result::Result<(), ExternalAggregationError> {
    if requested != canonical {
        return Err(ExternalAggregationError::InvalidArgument(
            "l1_block_hash does not match l1_block_number".to_string(),
        ));
    }
    Ok(())
}

/// Return completed ranges from `last_proven_block` up to the first gap or uncovered L1 head.
#[cfg(feature = "agglayer")]
fn ranges_covered_by_checkpoint(
    ranges: &[OPSuccinctRequest],
    last_proven_block: i64,
    checkpoint: i64,
) -> Result<&[OPSuccinctRequest]> {
    let eligible = ranges.iter().take_while(|range| {
        range.l1_head_block_number.is_some_and(|head| (0..=checkpoint).contains(&head))
    });
    let count =
        contiguous_prefix_len(last_proven_block, eligible.map(|r| (r.start_block, r.end_block)))?;
    Ok(&ranges[..count])
}

/// Select the L1 block number to checkpoint for an aggregation proof.
///
/// The aggregation guest walks L1 headers back from the checkpointed head *by hash* and requires
/// every range proof's `l1Head` to lie on that chain, so the checkpoint must be at or after
/// `batch_max_l1_head` (the largest `l1Head` among the aggregated range proofs). We floor a
/// reorg-stable `safe` head at that value:
/// - `safe` keeps the checkpoint inside the EVM `blockhash` window (256 blocks) and immune to tip
///   reorgs. Under `L1_BLOCK_TAG=finalized|safe`, range `l1Head`s are <= safe, so this is the
///   selected block.
/// - The floor guarantees coverage under `L1_BLOCK_TAG=latest`, where a range `l1Head` can be newer
///   than `safe`. Note the floor is by *number*; the guest enforces by *hash*, so the two agree
///   only on the canonical chain. A boot `l1Head` above `safe` that is later orphaned stays
///   reorg-exposed — an inherent property of `latest`, not resolved here.
///
/// `None` (no completed range proof has a recorded `l1_head_block_number`) falls back to `safe`.
fn select_checkpoint_block_number(safe_block_number: u64, batch_max_l1_head: Option<u64>) -> u64 {
    batch_max_l1_head.map_or(safe_block_number, |max| max.max(safe_block_number))
}

/// Return the end of the completed range chain beginning at `expected_start`.
fn highest_contiguous_end(
    expected_start: i64,
    completed_ranges: &[(i64, i64)],
) -> Result<Option<i64>> {
    let count = contiguous_prefix_len(expected_start, completed_ranges.iter().copied())?;
    Ok(completed_ranges[..count].last().map(|&(_, end)| end))
}

/// Count consecutive ranges from the expected start. A gap can occur when proofs finish out of
/// order.
fn contiguous_prefix_len(
    expected_start: i64,
    ranges: impl Iterator<Item = (i64, i64)>,
) -> Result<usize> {
    let mut current_end = expected_start;
    let mut count = 0;
    for (start, end) in ranges {
        if start > current_end {
            break;
        }
        if start < current_end {
            return Err(anyhow!(
                "Completed range ({start}, {end}] overlaps the contiguous chain ending at {current_end}"
            ));
        }
        if end <= start {
            return Err(anyhow!("Completed range ({start}, {end}] is empty or reversed"));
        }

        current_end = end;
        count += 1;
    }

    Ok(count)
}

async fn handle_terminal_proof_failure_before_request_details<F, FailureFut, DetailsFut, T>(
    request: OPSuccinctRequest,
    status: &GetProofRequestStatusResponse,
    current_time: u64,
    handle_failed: F,
    request_details: DetailsFut,
) -> Result<Option<T>>
where
    F: FnOnce(OPSuccinctRequest, i32) -> FailureFut,
    FailureFut: Future<Output = Result<()>>,
    DetailsFut: Future<Output = Result<T>>,
{
    if current_time > status.deadline() {
        if let Err(error) = handle_failed(request.clone(), status.execution_status()).await {
            ValidityGauge::RetryErrorCount.increment(1.0);
            return Err(error);
        }

        ValidityGauge::ProofRequestRetryCount.increment(1.0);
        ValidityGauge::ProofRequestTimeoutErrorCount.increment(1.0);

        warn!(
            proof_id = request.id,
            start_block = request.start_block,
            end_block = request.end_block,
            req_type = ?request.req_type,
            deadline = status.deadline(),
            current_time,
            "Proof request timed out"
        );
        return Ok(None);
    }

    if status.fulfillment_status() != FulfillmentStatus::Unfulfillable as i32 {
        return Ok(Some(request_details.await?));
    }

    match request.req_type {
        RequestType::Range => {
            warn!(
                proof_id = request.id,
                start_block = request.start_block,
                end_block = request.end_block,
                proof_request_time = ?request.proof_request_time,
                total_tx_fees = %request.total_tx_fees,
                total_transactions = request.total_nb_transactions,
                witnessgen_duration_s = request.witnessgen_duration,
                total_eth_gas_used = request.total_eth_gas_used,
                total_l1_fees = %request.total_l1_fees,
                execution_status = ?status.execution_status(),
                "Range proof request failed - unfulfillable"
            );
        }
        RequestType::Aggregation => {
            warn!(
                proof_id = request.id,
                start_block = request.start_block,
                end_block = request.end_block,
                witnessgen_duration_s = request.witnessgen_duration,
                execution_status = ?status.execution_status(),
                "Aggregation proof request failed - unfulfillable"
            );
        }
    }

    handle_failed(request, status.execution_status()).await?;
    ValidityGauge::ProofRequestRetryCount.increment(1.0);
    Ok(None)
}

/// Configuration for the driver.
pub struct DriverConfig {
    pub network_prover: Option<Arc<NetworkProver>>,
    pub fetcher: Arc<OPSuccinctDataFetcher>,
    pub driver_db_client: Arc<DriverDBClient>,
    pub signer: SignerLock,
    pub loop_interval: u64,
}
/// Type alias for a map of task IDs to their join handles and associated requests
pub type TaskMap = HashMap<i64, (tokio::task::JoinHandle<Result<()>>, OPSuccinctRequest)>;

pub struct Proposer<P, H: OPSuccinctHost>
where
    P: Provider + 'static,
{
    driver_config: DriverConfig,
    contract_config: ContractConfig<P>,
    program_config: ProgramConfig,
    requester_config: RequesterConfig,
    proof_requester: Arc<OPSuccinctProofRequester<H>>,
    tasks: Arc<Mutex<TaskMap>>,
}

impl<P, H: OPSuccinctHost> Proposer<P, H>
where
    P: Provider + 'static + Clone,
{
    pub async fn new(
        provider: P,
        db_client: Arc<DriverDBClient>,
        fetcher: Arc<OPSuccinctDataFetcher>,
        requester_config: RequesterConfig,
        signer: SignerLock,
        loop_interval: u64,
        host: Arc<H>,
    ) -> Result<Self> {
        let is_cluster = is_cluster_mode();
        #[cfg(feature = "agglayer")]
        validate_external_prover_mode(is_cluster)?;
        anyhow::ensure!(
            !requester_config.private_stdin || (!requester_config.mock && !is_cluster),
            "PRIVATE_STDIN only applies to SP1 network proof requests; disable mock mode and SP1_PROVER=cluster"
        );

        // This check prevents users from running multiple proposers for the same chain at the same
        // time.
        let is_locked = db_client
            .is_chain_locked(
                requester_config.l1_chain_id,
                requester_config.l2_chain_id,
                Duration::from_secs(loop_interval),
            )
            .await?;
        if is_locked {
            return Err(anyhow!(
                "There is another proposer for the same chain connected to the database. Only one proposer can be connected to the database for a chain at a time."
            ));
        }

        // Add the chain lock to the database.
        db_client
            .add_chain_lock(requester_config.l1_chain_id, requester_config.l2_chain_id)
            .await?;

        let cluster_config =
            if is_cluster { Some(Arc::new(ClusterProofConfig::from_env().await?)) } else { None };
        let cluster_handles: Arc<Mutex<HashMap<i64, ClusterProofHandle>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (range_pk, range_vk, agg_pk, agg_vk, network_prover) = if is_cluster {
            let (range_pk, range_vk, agg_pk, agg_vk) = cluster_setup_keys().await?;
            (range_pk, range_vk, agg_pk, agg_vk, None)
        } else {
            let network_signer = get_network_signer(requester_config.use_kms_requester).await?;
            let network_mode = determine_network_mode(
                requester_config.range_proof_strategy,
                requester_config.agg_proof_strategy,
            )?;
            let network_prover =
                Arc::new(build_network_prover(network_mode, network_signer).await?);
            let range_pk = network_prover.setup(Elf::Static(get_range_elf_embedded())).await?;
            let range_vk = range_pk.verifying_key().clone();
            let agg_pk = network_prover.setup(Elf::Static(AGGREGATION_ELF)).await?;
            let agg_vk = agg_pk.verifying_key().clone();
            (range_pk, range_vk, agg_pk, agg_vk, Some(network_prover))
        };

        let range_vkey_commitment = B256::from(range_vk.vk.hash_bytes());
        let agg_vkey_hash = B256::from_str(&agg_vk.bytes32())?;
        let rollup_config_hash = hash_rollup_config(
            fetcher
                .rollup_config
                .as_ref()
                .ok_or_else(|| anyhow!("Rollup config must be set to initialize the proposer."))?,
        );

        let program_config = ProgramConfig {
            range_vk: Arc::new(range_vk),
            range_pk: Arc::new(range_pk),
            agg_vk: Arc::new(agg_vk),
            agg_pk: Arc::new(agg_pk),
            commitments: CommitmentConfig {
                range_vkey_commitment,
                agg_vkey_hash,
                rollup_config_hash,
            },
        };
        program_config.log();

        let proof_requester = Arc::new(OPSuccinctProofRequester::new(
            host,
            network_prover.clone(),
            fetcher.clone(),
            db_client.clone(),
            program_config.clone(),
            requester_config.mock,
            is_cluster,
            cluster_config,
            cluster_handles,
            requester_config.range_proof_strategy,
            requester_config.agg_proof_strategy,
            requester_config.agg_proof_mode,
            requester_config.safe_db_fallback,
            requester_config.max_price_per_pgu,
            requester_config.proving_timeout,
            requester_config.range_cycle_limit,
            requester_config.range_gas_limit,
            requester_config.agg_cycle_limit,
            requester_config.agg_gas_limit,
            requester_config.whitelist.clone(),
            requester_config.private_stdin,
            requester_config.min_auction_period,
            requester_config.auction_timeout,
        )?);

        let l2oo_contract =
            OPSuccinctL2OOContract::new(requester_config.l2oo_address, provider.clone());

        let dgf_contract =
            DisputeGameFactoryContract::new(requester_config.dgf_address, provider.clone());

        let proposer = Proposer {
            driver_config: DriverConfig {
                network_prover,
                fetcher,
                driver_db_client: db_client,
                signer,
                loop_interval,
            },
            contract_config: ContractConfig {
                l2oo_address: requester_config.l2oo_address,
                dgf_address: requester_config.dgf_address,
                l2oo_contract,
                dgf_contract,
            },
            program_config,
            requester_config,
            proof_requester,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        };
        Ok(proposer)
    }

    /// Use the in-memory index of the highest block number to add new ranges to the database.
    #[tracing::instrument(name = "proposer.add_new_ranges", skip(self))]
    pub async fn add_new_ranges(&self) -> Result<()> {
        // Get the latest proposed block number on the contract.
        let latest_proposed_block_number = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await?;

        let finalized_block_number =
            self.driver_config.fetcher.get_max_provable_l2_block_number().await?;
        tracing::debug!("Found max provable L2 block number: {}", finalized_block_number);

        // Get all active (non-failed) requests with the same commitment config and start block >=
        // latest_proposed_block_number. These requests are non-overlapping.
        let mut requests = self
            .driver_config
            .driver_db_client
            .fetch_ranges_after_block(
                &[
                    RequestStatus::Unrequested,
                    RequestStatus::WitnessGeneration,
                    RequestStatus::Execution,
                    RequestStatus::Prove,
                    RequestStatus::Complete,
                ],
                latest_proposed_block_number as i64,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        // Sort the requests by start block.
        requests.sort_by_key(|r| r.0);

        let disjoint_ranges = find_gaps(
            latest_proposed_block_number as i64,
            finalized_block_number as i64,
            &requests,
        );

        let use_gas_limit = self.requester_config.evm_gas_limit > 0;
        let mut all_block_infos = HashMap::new();
        let ranges_to_prove = if use_gas_limit {
            // Use gas-based splitting
            for &Range { start, end } in &disjoint_ranges {
                if start < end {
                    let block_data = self
                        .driver_config
                        .fetcher
                        .get_l2_block_data_range(start as u64, end as u64)
                        .await?;

                    for block_info in block_data {
                        all_block_infos.insert(block_info.block_number as i64, block_info);
                    }
                }
            }

            get_ranges_to_prove_by_gas(
                &disjoint_ranges,
                self.requester_config.evm_gas_limit,
                self.requester_config.range_proof_interval as i64,
                &all_block_infos,
            )?
        } else {
            // Use block-based splitting
            get_ranges_to_prove_by_blocks(
                &disjoint_ranges,
                self.requester_config.range_proof_interval as i64,
            )
        };

        // Sort the prefetched block metadata once so each range can reuse a contiguous slice
        // instead of rescanning the entire catch-up backlog for every request.
        let mut all_block_infos = all_block_infos.into_values().collect::<Vec<_>>();
        all_block_infos.sort_by_key(|block_info| block_info.block_number);

        if ranges_to_prove.is_empty() {
            warn!("No range proof requests inserted into the database.")
        } else {
            info!("Inserting {} range proof requests into the database.", ranges_to_prove.len());

            // Gas-based splitting already fetched every block. Reuse those results instead
            // of issuing a second set of block and receipt RPC requests.
            let mode =
                if self.requester_config.mock { RequestMode::Mock } else { RequestMode::Real };
            let new_range_requests = if use_gas_limit {
                ranges_to_prove
                    .into_iter()
                    .map(|range| {
                        let start_index = all_block_infos.partition_point(|block_info| {
                            block_info.block_number as i64 <= range.start
                        });
                        let end_index = all_block_infos.partition_point(|block_info| {
                            block_info.block_number as i64 <= range.end
                        });
                        let block_data = all_block_infos[start_index..end_index].to_vec();
                        anyhow::ensure!(
                            block_data.len() as i64 == range.end - range.start,
                            "Missing prefetched block data for range ({}, {}]",
                            range.start,
                            range.end
                        );

                        Ok(OPSuccinctRequest::new_range_request(
                            mode,
                            range.start,
                            range.end,
                            self.program_config.commitments.range_vkey_commitment,
                            self.program_config.commitments.rollup_config_hash,
                            block_data,
                            self.requester_config.l1_chain_id,
                            self.requester_config.l2_chain_id,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                stream::iter(ranges_to_prove)
                    .map(|range| {
                        OPSuccinctRequest::create_range_request(
                            mode,
                            range.start,
                            range.end,
                            self.program_config.commitments.range_vkey_commitment,
                            self.program_config.commitments.rollup_config_hash,
                            self.requester_config.l1_chain_id,
                            self.requester_config.l2_chain_id,
                            self.driver_config.fetcher.clone(),
                        )
                    })
                    .buffered(self.requester_config.rpc_concurrency)
                    .try_collect::<Vec<OPSuccinctRequest>>()
                    .await?
            };

            // Insert the new range proof requests into the database.
            self.driver_config.driver_db_client.insert_requests(&new_range_requests).await?;

            // Log details for each created range proof request.
            for request in &new_range_requests {
                debug!(
                    start_block = request.start_block,
                    end_block = request.end_block,
                    "Range proof request created and inserted into database"
                );
            }
        }

        Ok(())
    }

    /// Verify that active completed range proofs still reference canonical L1 blocks.
    async fn reconcile_completed_range_canonicality(&self) -> Result<bool> {
        let latest_proposed_block = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await? as i64;
        let db = &self.driver_config.driver_db_client;
        let commitments = &self.program_config.commitments;
        let l1_chain_id = self.requester_config.l1_chain_id;
        let l2_chain_id = self.requester_config.l2_chain_id;

        let missing = db
            .fetch_missing_range_metadata(
                commitments,
                latest_proposed_block,
                l1_chain_id,
                l2_chain_id,
                RANGE_METADATA_HYDRATION_LIMIT + 1,
            )
            .await?;
        let more_metadata_remains = missing.len() > RANGE_METADATA_HYDRATION_LIMIT as usize;

        for range in missing.iter().take(RANGE_METADATA_HYDRATION_LIMIT as usize) {
            let proof_bytes = range.proof.as_ref().ok_or_else(|| {
                anyhow!(
                    "Completed range ({}, {}] has no proof bytes",
                    range.start_block,
                    range.end_block
                )
            })?;
            let mut proof: SP1ProofWithPublicValues = bincode::deserialize(proof_bytes)
                .with_context(|| {
                    format!(
                        "Failed to deserialize completed range ({}, {}]",
                        range.start_block, range.end_block
                    )
                })?;
            let boot_info: BootInfoStruct = proof.public_values.read();
            let expected_end_block =
                u64::try_from(range.end_block).context("Completed range end block is negative")?;
            anyhow::ensure!(
                boot_info.l2BlockNumber == expected_end_block,
                "Completed range ({}, {}] reports L2 block {}",
                range.start_block,
                range.end_block,
                boot_info.l2BlockNumber
            );
            anyhow::ensure!(
                boot_info.rollupConfigHash == commitments.rollup_config_hash,
                "Completed range ({}, {}] has a different rollup config hash",
                range.start_block,
                range.end_block
            );

            let l1_head_number = if let Some(number) = range.l1_head_block_number {
                u64::try_from(number).context("Completed range L1 head number is negative")?
            } else {
                self.driver_config.fetcher.get_l1_header(boot_info.l1Head.into()).await?.number
            };
            db.update_l1_head(
                range.id,
                i64::try_from(l1_head_number).context("Completed range L1 head is too large")?,
                boot_info.l1Head,
            )
            .await?;
        }

        if more_metadata_remains {
            info!(
                hydrated = RANGE_METADATA_HYDRATION_LIMIT,
                "Deferring proof scheduling while legacy range metadata is hydrated"
            );
            return Ok(false);
        }

        let completed_ranges = db
            .fetch_completed_range_metadata(
                commitments,
                latest_proposed_block,
                l1_chain_id,
                l2_chain_id,
            )
            .await?;
        let mut canonical_hashes = HashMap::new();

        for range in &completed_ranges {
            let l1_head_number = range.l1_head_block_number.ok_or_else(|| {
                anyhow!(
                    "Completed range ({}, {}] has no L1 head number",
                    range.start_block,
                    range.end_block
                )
            })?;
            let l1_head_number = u64::try_from(l1_head_number)
                .context("Completed range L1 head number is negative")?;
            if let std::collections::hash_map::Entry::Vacant(entry) =
                canonical_hashes.entry(l1_head_number)
            {
                let header =
                    self.driver_config.fetcher.get_l1_header(l1_head_number.into()).await?;
                entry.insert(header.hash_slow());
            }
        }

        let mut stale_range_ids = Vec::new();
        for range in &completed_ranges {
            let l1_head_number = u64::try_from(range.l1_head_block_number.ok_or_else(|| {
                anyhow!(
                    "Completed range ({}, {}] has no L1 head number",
                    range.start_block,
                    range.end_block
                )
            })?)
            .context("Completed range L1 head number is negative")?;
            let stored_hash_bytes = range.l1_head_block_hash.as_deref().ok_or_else(|| {
                anyhow!(
                    "Completed range ({}, {}] has no L1 head hash",
                    range.start_block,
                    range.end_block
                )
            })?;
            let stored_hash = B256::try_from(stored_hash_bytes).map_err(|_| {
                anyhow!(
                    "Completed range ({}, {}] has an invalid L1 head hash",
                    range.start_block,
                    range.end_block
                )
            })?;
            let canonical_hash = canonical_hashes.get(&l1_head_number).ok_or_else(|| {
                anyhow!("Canonical L1 hash was not fetched for block {l1_head_number}")
            })?;
            if canonical_hash != &stored_hash {
                stale_range_ids.push(range.id);
                warn!(
                    request_id = range.id,
                    start_block = range.start_block,
                    end_block = range.end_block,
                    l1_head_number,
                    ?stored_hash,
                    ?canonical_hash,
                    "Completed range proof references a noncanonical L1 block"
                );
            }
        }

        let (range_count, aggregation_count) = db
            .invalidate_noncanonical_ranges(&stale_range_ids, commitments, l1_chain_id, l2_chain_id)
            .await?;
        if range_count > 0 {
            warn!(range_count, aggregation_count, "Invalidated noncanonical proof requests");
        }

        Ok(true)
    }

    /// Handle all proof requests in the Prove state.
    ///
    /// No-op in mock mode (proofs are generated synchronously).
    /// In cluster mode, polls each request via `process_cluster_proof_status`.
    /// In network mode, polls each request via `process_proof_request_status`.
    #[tracing::instrument(name = "proposer.handle_proving_requests", skip(self))]
    pub async fn handle_proving_requests(&self) -> Result<()> {
        if self.proof_requester.is_synchronous_proving() {
            return Ok(());
        }

        let prove_requests = self
            .driver_config
            .driver_db_client
            .fetch_requests_by_status(
                RequestStatus::Prove,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        for request in prove_requests {
            if self.proof_requester.cluster {
                // Cluster mode: catch errors per-request so a single failed poll doesn't
                // abort processing of remaining Prove requests.
                if let Err(e) = self.process_cluster_proof_status(request).await {
                    warn!(error = ?e, "Error processing cluster proof status");
                }
            } else {
                self.process_proof_request_status(request).await?;
            }
        }

        Ok(())
    }

    /// Process a single OP Succinct request's proof status.
    #[tracing::instrument(name = "proposer.process_proof_request_status", skip(self, request))]
    pub async fn process_proof_request_status(&self, request: OPSuccinctRequest) -> Result<()> {
        let network_prover = self
            .driver_config
            .network_prover
            .as_ref()
            .context("network_prover required for proof status polling")?;

        if let Some(proof_request_id) = request.proof_request_id.as_ref() {
            let proof_request_id = B256::from_slice(proof_request_id);
            let (status, proof) = self
                .network_call_with_timeout(
                    network_prover.get_proof_status(proof_request_id),
                    "waiting for proof status",
                    &request,
                )
                .await?;

            // Check if current time exceeds deadline. If so, the proof has timed out.
            let current_time =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
            let request_invalidated =
                self.driver_config.driver_db_client.is_request_invalidated(request.id).await?;

            if request_invalidated &&
                (status.fulfillment_status() == FulfillmentStatus::Fulfilled as i32 ||
                    status.fulfillment_status() == FulfillmentStatus::Unfulfillable as i32 ||
                    current_time > status.deadline())
            {
                self.driver_config.driver_db_client.finish_invalidated_request(request.id).await?;
                return Ok(());
            }

            if request_invalidated {
                if network_prover.network_mode() == NetworkMode::Mainnet {
                    let request_details = self
                        .network_call_with_timeout(
                            network_prover.get_proof_request(proof_request_id),
                            "waiting for proof request details",
                            &request,
                        )
                        .await?;

                    if request_details.as_ref().is_some_and(|details| {
                        details.fulfillment_status == FulfillmentStatus::Requested as i32
                    }) {
                        self.network_call_with_timeout(
                            network_prover.cancel_request(proof_request_id),
                            "cancelling invalidated proof request",
                            &request,
                        )
                        .await?;
                        self.driver_config
                            .driver_db_client
                            .finish_invalidated_request(request.id)
                            .await?;
                    }
                }
                return Ok(());
            }

            let request_details = async {
                if status.fulfillment_status() == FulfillmentStatus::Fulfilled as i32 ||
                    network_prover.network_mode() != NetworkMode::Mainnet
                {
                    return Ok(None);
                }

                self.network_call_with_timeout(
                    network_prover.get_proof_request(proof_request_id),
                    "waiting for proof request details",
                    &request,
                )
                .await
            };
            let Some(request_details) = handle_terminal_proof_failure_before_request_details(
                request.clone(),
                &status,
                current_time,
                |request, execution_status| {
                    self.proof_requester.handle_failed_request(request, execution_status)
                },
                request_details,
            )
            .await?
            else {
                return Ok(());
            };

            // If the proof request has been fulfilled, update the request to status Complete and
            // add the proof bytes to the database.
            if status.fulfillment_status() == FulfillmentStatus::Fulfilled as i32 {
                let proof: SP1ProofWithPublicValues = proof.ok_or_else(|| {
                    anyhow!(
                        "Network reported Fulfilled but returned no proof for request {}",
                        request.id
                    )
                })?;

                let proof_bytes = match proof.proof {
                    // If it's a compressed proof, serialize with bincode.
                    SP1Proof::Compressed(_) => bincode::serialize(&proof)?,
                    // If it's Groth16 or PLONK, get the on-chain proof bytes.
                    SP1Proof::Groth16(_) | SP1Proof::Plonk(_) => proof.bytes(),
                    SP1Proof::Core(_) => return Err(anyhow!("Core proofs are not supported.")),
                };

                // Add the completed proof to the database.
                let stored = self
                    .driver_config
                    .driver_db_client
                    .update_proof_to_complete(request.id, &proof_bytes)
                    .await?;
                anyhow::ensure!(stored, "Request {} could not transition to Complete", request.id);
                // Update the prove_duration based on the current time and the proof_request_time.
                self.driver_config.driver_db_client.update_prove_duration(request.id).await?;

                if let Some(proof_request) = self
                    .network_call_with_timeout(
                        network_prover.get_proof_request(proof_request_id),
                        "fetching execution statistics",
                        &request,
                    )
                    .await?
                {
                    let execution_statistics = RequestExecutionStatistics::from(&proof_request);

                    // Write the execution data to the database.
                    self.driver_config
                        .driver_db_client
                        .insert_execution_statistics(
                            request.id,
                            serde_json::to_value(execution_statistics)?,
                            0,
                        )
                        .await?;
                }

                // Log completion of range and aggregation proofs.
                match request.req_type {
                    RequestType::Range => {
                        info!(
                            proof_id = request.id,
                            start_block = request.start_block,
                            end_block = request.end_block,
                            proof_request_time = ?request.proof_request_time,
                            total_tx_fees = %request.total_tx_fees,
                            total_transactions = request.total_nb_transactions,
                            witnessgen_duration_s = request.witnessgen_duration,
                            prove_duration_s = request.prove_duration,
                            total_eth_gas_used = request.total_eth_gas_used,
                            total_l1_fees = %request.total_l1_fees,
                            "Range proof completed successfully"
                        );
                    }
                    RequestType::Aggregation => {
                        info!(
                            proof_id = request.id,
                            start_block = request.start_block,
                            end_block = request.end_block,
                            witnessgen_duration_s = request.witnessgen_duration,
                            prove_duration_s = request.prove_duration,
                            "Aggregation proof completed successfully"
                        );
                    }
                }
                return Ok(());
            }

            if network_prover.network_mode() == NetworkMode::Mainnet {
                if let Some(request_details) = request_details {
                    let auction_deadline =
                        request_details.created_at + self.requester_config.auction_timeout;
                    if auction_timed_out(
                        request.req_type,
                        request_details.fulfillment_status,
                        current_time,
                        auction_deadline,
                    ) {
                        self.network_call_with_timeout(
                            network_prover.cancel_request(proof_request_id),
                            "cancelling proof request",
                            &request,
                        )
                        .await?;

                        match self.proof_requester.handle_cancelled_request(request.clone()).await {
                            Ok(_) => ValidityGauge::ProofRequestRetryCount.increment(1.0),
                            Err(e) => {
                                ValidityGauge::RetryErrorCount.increment(1.0);
                                return Err(e);
                            }
                        }

                        ValidityGauge::ProofRequestTimeoutErrorCount.increment(1.0);

                        warn!(
                            proof_id = request.id,
                            start_block = request.start_block,
                            end_block = request.end_block,
                            req_type = ?request.req_type,
                            auction_deadline,
                            current_time,
                            "Proof request auction deadline exceeded"
                        );
                    }
                }
            }
        } else {
            // There should never be a proof request in Prove status without a proof request id.
            tracing::warn!(id = request.id, start_block = request.start_block, end_block = request.end_block, req_type = ?request.req_type, "Request has no proof request id");
        }

        Ok(())
    }

    /// Fail a cluster proof request: increment the appropriate error gauge, mark
    /// the request as failed (with potential split-retry), and remove the in-memory handle.
    async fn fail_cluster_request(&self, request: &OPSuccinctRequest) -> Result<()> {
        // Remove the in-memory handle first so it doesn't leak if the DB update below fails.
        self.proof_requester.cluster_handles.lock().await.remove(&request.id);

        match request.req_type {
            RequestType::Range => ValidityGauge::RangeProofRequestErrorCount.increment(1.0),
            RequestType::Aggregation => ValidityGauge::AggProofRequestErrorCount.increment(1.0),
        }

        match self
            .proof_requester
            .handle_failed_request(
                request.clone(),
                ExecutionStatus::UnspecifiedExecutionStatus as i32,
            )
            .await
        {
            Ok(_) => ValidityGauge::ProofRequestRetryCount.increment(1.0),
            Err(e) => {
                ValidityGauge::RetryErrorCount.increment(1.0);
                return Err(e);
            }
        }

        Ok(())
    }

    /// Process a single cluster proof request's status by polling the cluster.
    ///
    /// Handles:
    /// - Handle lookup from in-memory map, or reconstruction from DB on restart
    /// - Wall-clock timeout via `proof_request_time`
    /// - Proof completion (serialize and store)
    /// - Transient vs permanent poll errors (3 consecutive failures = permanent)
    #[tracing::instrument(name = "proposer.process_cluster_proof_status", skip(self, request))]
    async fn process_cluster_proof_status(&self, request: OPSuccinctRequest) -> Result<()> {
        let cluster_config = self
            .proof_requester
            .cluster_config
            .as_ref()
            .context("cluster_config required for cluster proof polling")?;
        let invalidated =
            self.driver_config.driver_db_client.is_request_invalidated(request.id).await?;

        // 1. Wall-clock timeout check — runs before handle lookup/reconstruction so we skip
        //    unnecessary deserialization and lock acquisition for already-timed-out proofs.
        if let Some(proof_request_time) = request.proof_request_time {
            let elapsed = Utc::now().naive_utc() - proof_request_time;
            if elapsed.num_seconds().max(0) > self.proof_requester.proving_timeout as i64 {
                warn!(
                    request_id = request.id,
                    start_block = request.start_block,
                    end_block = request.end_block,
                    req_type = ?request.req_type,
                    elapsed_secs = elapsed.num_seconds(),
                    proving_timeout = self.proof_requester.proving_timeout,
                    "Cluster proof exceeded wall-clock timeout"
                );

                if invalidated {
                    self.proof_requester.cluster_handles.lock().await.remove(&request.id);
                    self.driver_config
                        .driver_db_client
                        .finish_invalidated_request(request.id)
                        .await?;
                } else {
                    self.fail_cluster_request(&request).await?;
                }
                ValidityGauge::ProofRequestTimeoutErrorCount.increment(1.0);

                return Ok(());
            }
        }

        // 2. Look up or reconstruct the proof handle. Lock is acquired narrowly: once for the
        //    lookup, and (on miss) once more for insert.
        let proof_request = {
            let cached = self
                .proof_requester
                .cluster_handles
                .lock()
                .await
                .get(&request.id)
                .map(|h| h.proof_request.clone());

            if let Some(pr) = cached {
                pr
            } else {
                // Reconstruct from DB (restart recovery).
                let handle_json_value = request.cluster_proof_handle.as_ref().ok_or_else(|| {
                    anyhow!(
                        "Cluster proof request {} in Prove status has no cluster_proof_handle",
                        request.id
                    )
                })?;
                let handle_json: ClusterProofHandleJson =
                    serde_json::from_value(handle_json_value.clone())?;

                let proof_request_time = request.proof_request_time.ok_or_else(|| {
                    anyhow!(
                        "Cluster proof request {} in Prove status has no proof_request_time",
                        request.id
                    )
                })?;

                let elapsed = Utc::now().naive_utc() - proof_request_time;
                let total_timeout = Duration::from_secs(self.proof_requester.proving_timeout);
                let remaining = total_timeout
                    .checked_sub(Duration::from_secs(elapsed.num_seconds().max(0) as u64))
                    .unwrap_or(Duration::ZERO);

                let proof_request = reconstruct_proof_request(&handle_json, remaining);

                self.proof_requester.cluster_handles.lock().await.insert(
                    request.id,
                    ClusterProofHandle {
                        proof_request: proof_request.clone(),
                        consecutive_poll_failures: 0,
                    },
                );

                info!(
                    request_id = request.id,
                    start_block = request.start_block,
                    end_block = request.end_block,
                    remaining_timeout_secs = remaining.as_secs(),
                    "Reconstructed cluster proof handle from DB"
                );

                proof_request
            }
        };

        // 3. Poll the cluster for proof status.
        match cluster_poll_proof(cluster_config, proof_request).await {
            Ok(Some(results)) => {
                if invalidated {
                    self.proof_requester.cluster_handles.lock().await.remove(&request.id);
                    self.driver_config
                        .driver_db_client
                        .finish_invalidated_request(request.id)
                        .await?;
                    return Ok(());
                }

                // Proof complete — convert and store.
                let proof = SP1ProofWithPublicValues::from(results.proof);

                let proof_bytes = match proof.proof {
                    SP1Proof::Compressed(_) => bincode::serialize(&proof)?,
                    SP1Proof::Groth16(_) | SP1Proof::Plonk(_) => proof.bytes(),
                    SP1Proof::Core(_) => return Err(anyhow!("Core proofs are not supported.")),
                };

                let stored = self
                    .driver_config
                    .driver_db_client
                    .update_proof_to_complete(request.id, &proof_bytes)
                    .await?;
                anyhow::ensure!(stored, "Request {} could not transition to Complete", request.id);
                self.driver_config.driver_db_client.update_prove_duration(request.id).await?;

                let prove_duration_s = request
                    .proof_request_time
                    .map(|t| (Utc::now().naive_utc() - t).num_seconds())
                    .unwrap_or(0);

                match request.req_type {
                    RequestType::Range => {
                        info!(
                            request_id = request.id,
                            start_block = request.start_block,
                            end_block = request.end_block,
                            prove_duration_s,
                            total_tx_fees = %request.total_tx_fees,
                            total_transactions = request.total_nb_transactions,
                            witnessgen_duration_s = request.witnessgen_duration,
                            total_eth_gas_used = request.total_eth_gas_used,
                            total_l1_fees = %request.total_l1_fees,
                            "Range proof completed via cluster"
                        );
                    }
                    RequestType::Aggregation => {
                        info!(
                            request_id = request.id,
                            start_block = request.start_block,
                            end_block = request.end_block,
                            prove_duration_s,
                            witnessgen_duration_s = request.witnessgen_duration,
                            "Aggregation proof completed via cluster"
                        );
                    }
                }

                self.proof_requester.cluster_handles.lock().await.remove(&request.id);
            }
            Ok(None) => {
                // Still pending — reset failure counter.
                let mut handles = self.proof_requester.cluster_handles.lock().await;
                if let Some(handle) = handles.get_mut(&request.id) {
                    handle.consecutive_poll_failures = 0;
                }
            }
            Err(e) => {
                // Poll error — distinguish transient vs permanent.
                // Acquire the lock once and both increment + optionally remove in the same scope.
                let should_fail = {
                    let mut handles = self.proof_requester.cluster_handles.lock().await;
                    if let Some(handle) = handles.get_mut(&request.id) {
                        handle.consecutive_poll_failures += 1;
                        handle.consecutive_poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES
                    } else {
                        true
                    }
                };

                if should_fail {
                    warn!(
                        request_id = request.id,
                        start_block = request.start_block,
                        end_block = request.end_block,
                        req_type = ?request.req_type,
                        error = %e,
                        "Cluster proof poll failed permanently"
                    );

                    if invalidated {
                        self.proof_requester.cluster_handles.lock().await.remove(&request.id);
                        self.driver_config
                            .driver_db_client
                            .finish_invalidated_request(request.id)
                            .await?;
                    } else {
                        self.fail_cluster_request(&request).await?;
                    }
                } else {
                    warn!(
                        request_id = request.id,
                        start_block = request.start_block,
                        end_block = request.end_block,
                        req_type = ?request.req_type,
                        error = %e,
                        "Cluster proof poll failed transiently, will retry next iteration"
                    );
                }
            }
        }

        Ok(())
    }

    /// Create aggregation proofs based on the completed range proofs. The range proofs must be
    /// contiguous and have the same range vkey commitment. Assumes that the range proof retry
    /// logic guarantees that there is not two potential contiguous chains of range proofs.
    ///
    /// Only creates an Aggregation proof if there's not an Aggregation proof in progress with the
    /// same start block.
    #[tracing::instrument(name = "proposer.create_aggregation_proofs", skip(self))]
    pub async fn create_aggregation_proofs(&self) -> Result<()> {
        // Check if there's an Aggregation proof with the same start block AND range verification
        // key commitment AND aggregation vkey. If so, return.
        let latest_proposed_block_number = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await? as i64;

        // Get all active Aggregation proofs with the same start block, range vkey commitment, and
        // aggregation vkey.
        let active_agg_proofs_count = self
            .driver_config
            .driver_db_client
            .fetch_active_agg_proofs_count(
                latest_proposed_block_number as i64,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        if active_agg_proofs_count > 0 {
            tracing::debug!("There is already an Aggregation proof queued with the same start block, range vkey commitment, and aggregation vkey.");
            return Ok(());
        }

        // Get the completed range proofs with a start block greater than the latest proposed block
        // number. These blocks are sorted.
        let completed_range_proofs = self
            .driver_config
            .driver_db_client
            .fetch_completed_ranges(
                &self.program_config.commitments,
                latest_proposed_block_number as i64,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        // Get the highest block number of the completed range proofs.
        let Some(highest_proven_contiguous_block_number) =
            highest_contiguous_end(latest_proposed_block_number, &completed_range_proofs)?
        else {
            return Ok(());
        };

        // Get the submission interval from the contract.
        let contract_submission_interval: u64 =
            self.contract_config.l2oo_contract.submissionInterval().call().await?.to::<u64>();

        // Use the submission interval from the contract if it's greater than the one in the
        // proposer config.
        let submission_interval =
            contract_submission_interval.max(self.requester_config.submission_interval) as i64;

        debug!("Submission interval for aggregation proof: {}.", submission_interval);

        // If the highest proven contiguous block number is greater than the latest proposed block
        // number plus the submission interval, create an aggregation proof.
        if (highest_proven_contiguous_block_number - latest_proposed_block_number) >=
            submission_interval
        {
            // If an aggregation request with the same start block and end block and commitment
            // config exists, there's no need to checkpoint the L1 block hash.
            // Use the existing L1 block hash from the existing request.
            let existing_request = self
                .driver_config
                .driver_db_client
                .fetch_reusable_agg_checkpoint(
                    latest_proposed_block_number,
                    highest_proven_contiguous_block_number,
                    &self.program_config.commitments,
                    self.requester_config.l1_chain_id,
                    self.requester_config.l2_chain_id,
                )
                .await?;

            // Largest range-proof `l1Head` in the batch. The checkpoint must cover it (see
            // `select_checkpoint_block_number`), so it gates both reuse and fresh selection below.
            // `None` when no completed range proof has a recorded l1 head (e.g. proofs predating
            // the column), in which case `safe` is a sufficient floor.
            let batch_max_l1_head = self
                .driver_config
                .driver_db_client
                .get_max_l1_head_block_number_for_range(
                    latest_proposed_block_number,
                    highest_proven_contiguous_block_number,
                    &self.program_config.commitments,
                    self.requester_config.l1_chain_id,
                    self.requester_config.l2_chain_id,
                )
                .await?
                .map(u64::try_from)
                .transpose()
                .context("Range proof l1_head_block_number is negative")?;

            // If there's an existing aggregation request with the same start block, end block, and
            // commitment config, try to reuse its checkpoint as long as it still matches the
            // on-chain mapping and still covers the batch's max l1Head.
            let reuse_checkpoint = if let Some(existing_request) = existing_request {
                let existing_l1_block_hash = B256::from_slice(&existing_request.0);
                let existing_l1_block_number = existing_request.1;

                let existing_l1_block_number_u64 = u64::try_from(existing_l1_block_number)
                    .context("Existing checkpointed L1 block number is negative")?;

                let onchain_l1_block_hash = self
                    .contract_config
                    .l2oo_contract
                    .historicBlockHashes(U256::from(existing_l1_block_number_u64))
                    .call()
                    .await?
                    .0;

                if onchain_l1_block_hash == B256::ZERO {
                    warn!(
                        block_number = existing_l1_block_number,
                        "Historic block hash missing on-chain for cached checkpoint; re-checkpointing."
                    );
                    None
                } else if onchain_l1_block_hash != existing_l1_block_hash {
                    warn!(
                        block_number = existing_l1_block_number,
                        ?existing_l1_block_hash,
                        ?onchain_l1_block_hash,
                        "Historic block hash mismatch between database and contract; re-checkpointing."
                    );
                    None
                } else if batch_max_l1_head.is_some_and(|max| existing_l1_block_number_u64 < max) {
                    warn!(
                        block_number = existing_l1_block_number,
                        ?batch_max_l1_head,
                        "Cached checkpoint is below the batch's max l1Head; re-checkpointing."
                    );
                    None
                } else {
                    debug!(
                        block_number = existing_l1_block_number,
                        ?existing_l1_block_hash,
                        "Reusing cached checkpointed L1 block hash."
                    );
                    Some((existing_l1_block_hash, existing_l1_block_number))
                }
            } else {
                None
            };

            let (checkpointed_l1_block_hash, checkpointed_l1_block_number) = if let Some(reuse) =
                reuse_checkpoint
            {
                reuse
            } else {
                // Checkpoint a reorg-stable `safe` head, floored at the batch's max l1Head so the
                // aggregation guest's header walk covers every range proof (see
                // `select_checkpoint_block_number`).
                let safe_header = self.driver_config.fetcher.get_l1_header(BlockId::safe()).await?;

                let checkpoint_number =
                    select_checkpoint_block_number(safe_header.number, batch_max_l1_head);

                let checkpoint_header = if checkpoint_number == safe_header.number {
                    safe_header
                } else {
                    self.driver_config.fetcher.get_l1_header(checkpoint_number.into()).await?
                };

                // Checkpoint the L1 block hash.
                let transaction_request = self
                    .contract_config
                    .l2oo_contract
                    .checkpointBlockHash(U256::from(checkpoint_header.number))
                    .into_transaction_request();

                let receipt = self
                    .driver_config
                    .signer
                    .send_transaction_request_with_timeout(
                        self.driver_config.fetcher.as_ref().rpc_config.l1_rpc.clone(),
                        transaction_request,
                        self.requester_config.tx_confirmation_timeout,
                    )
                    .await?;

                // If transaction reverted, log the error.
                if !receipt.status() {
                    return Err(anyhow!("Checkpoint block transaction reverted: {:?}", receipt));
                }

                tracing::info!("Checkpointed L1 block number: {:?}.", checkpoint_header.number);

                (checkpoint_header.hash_slow(), checkpoint_header.number as i64)
            };

            // Create an aggregation proof request to cover the range with the checkpointed L1 block
            // hash.
            let agg_request = OPSuccinctRequest::new_agg_request(
                if self.requester_config.mock { RequestMode::Mock } else { RequestMode::Real },
                latest_proposed_block_number,
                highest_proven_contiguous_block_number,
                self.program_config.commitments.range_vkey_commitment,
                self.program_config.commitments.agg_vkey_hash,
                self.program_config.commitments.rollup_config_hash,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
                checkpointed_l1_block_number,
                checkpointed_l1_block_hash,
                self.driver_config.signer.address(),
            );

            self.driver_config.driver_db_client.insert_request(&agg_request).await?;

            info!(
                start_block = agg_request.start_block,
                end_block = agg_request.end_block,
                "Aggregation proof request created and inserted into database"
            );
        }

        Ok(())
    }

    /// Try one queued proof per loop. The requester reserves shared capacity before starting.
    #[tracing::instrument(name = "proposer.request_queued_proofs", skip(self))]
    async fn request_queued_proofs(&self) -> Result<()> {
        if let Some(request) = self.get_next_unrequested_proof().await? {
            info!(
                request_id = request.id,
                request_type = ?request.req_type,
                start_block = request.start_block,
                end_block = request.end_block,
                "Making proof request"
            );
            let request_clone = request.clone();
            let proof_requester = self.proof_requester.clone();
            let max_witnesses = self.requester_config.max_concurrent_witness_gen;
            let max_proofs = self.requester_config.max_concurrent_proof_requests;
            let mut tasks = self.tasks.lock().await;
            if tasks.contains_key(&request.id) {
                return Ok(());
            }
            let handle = tokio::spawn(async move {
                proof_requester.make_proof_request(request_clone, max_witnesses, max_proofs).await
            });
            tasks.insert(request.id, (handle, request));
        }

        Ok(())
    }

    /// Get the next unrequested proof from the database.
    ///
    /// If there is an Aggregation proof with the same start block, range vkey commitment, and
    /// aggregation vkey, return that. Otherwise, return a range proof with the lowest start
    /// block.
    async fn get_next_unrequested_proof(&self) -> Result<Option<OPSuccinctRequest>> {
        let latest_proposed_block_number = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await?;

        // External aggregation requests belong to their RPC task, including queued rows.
        if !cfg!(feature = "agglayer") {
            let unreq_agg_request = self
                .driver_config
                .driver_db_client
                .fetch_unrequested_agg_proof(
                    latest_proposed_block_number as i64,
                    &self.program_config.commitments,
                    self.requester_config.l1_chain_id,
                    self.requester_config.l2_chain_id,
                )
                .await?;

            if let Some(unreq_agg_request) = unreq_agg_request {
                // Fetch consecutive range proofs from the database associated with the aggregation
                // proof request.
                let range_proofs = self
                    .proof_requester
                    .db_client
                    .get_consecutive_complete_range_proofs(
                        unreq_agg_request.start_block,
                        unreq_agg_request.end_block,
                        &self.program_config.commitments,
                        self.requester_config.l1_chain_id,
                        self.requester_config.l2_chain_id,
                    )
                    .await?;

                // Validate the aggregation proof request
                match self.validate_aggregation_request(&range_proofs, &unreq_agg_request).await {
                    true => {
                        debug!(
                        "Aggregation request validated successfully: start_block={}, end_block={}",
                        unreq_agg_request.start_block, unreq_agg_request.end_block
                    );
                        return Ok(Some(unreq_agg_request));
                    }
                    false => {
                        debug!(
                        "Aggregation request validation failed, moving to range proofs: start_block={}, end_block={}",
                        unreq_agg_request.start_block, unreq_agg_request.end_block
                    );
                        ValidityGauge::AggProofValidationErrorCount.increment(1.0);
                        // Validation failed, continue to try fetching range proofs
                    }
                }
            }
        }

        let unreq_range_request = self
            .driver_config
            .driver_db_client
            .fetch_first_unrequested_range_proof(
                latest_proposed_block_number as i64,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        if let Some(unreq_range_request) = unreq_range_request {
            return Ok(Some(unreq_range_request));
        }

        Ok(None)
    }

    /// Validates an aggregation proof request by checking that:
    /// 1. There are no gaps between consecutive range proofs
    /// 2. There are no duplicate/overlapping range proofs
    /// 3. The range proofs cover the entire block range
    pub async fn validate_aggregation_request(
        &self,
        range_proofs: &[OPSuccinctRequest],
        agg_request: &OPSuccinctRequest,
    ) -> bool {
        debug!(
            "Validating aggregation proof request: start_block={}, end_block={}",
            agg_request.start_block, agg_request.end_block
        );

        // Log all constituent range proofs
        for (i, proof) in range_proofs.iter().enumerate() {
            debug!(
                "Range proof {}: start_block={}, end_block={}",
                i, proof.start_block, proof.end_block
            );
        }

        // If no range proofs found, validation fails
        if range_proofs.is_empty() {
            warn!(
                start_block = ?agg_request.start_block,
                end_block = ?agg_request.end_block,
                commitments = ?self.program_config.commitments,
                "No consecutive span proof range found for request"
            );
            return false;
        }

        let first_range_proof_request =
            range_proofs.first().expect("Range proofs should not be empty");

        let last_range_proof_request =
            range_proofs.last().expect("Range proofs should not be empty");

        if first_range_proof_request.start_block != agg_request.start_block {
            warn!(
                expected_start_block = ?agg_request.start_block,
                actual_start_block = ?first_range_proof_request.start_block,
                commitments = ?self.program_config.commitments,
                "Range proofs start block does not match aggregation request"
            );

            return false;
        }

        if last_range_proof_request.end_block != agg_request.end_block {
            warn!(
                expected_end_block = ?agg_request.end_block,
                actual_end_block = ?last_range_proof_request.end_block,
                commitments = ?self.program_config.commitments,
                "Range proofs end block does not match aggregation request"
            );
            return false;
        }

        // Check for gaps and duplicates / overlaps between consecutive proofs
        for i in 1..range_proofs.len() {
            let prev_proof = &range_proofs[i - 1];
            let curr_proof = &range_proofs[i];

            // Check for gap
            if prev_proof.end_block < curr_proof.start_block {
                debug!(
                    "Gap detected: proof {} ends at {} but proof {} starts at {}",
                    i - 1,
                    prev_proof.end_block,
                    i,
                    curr_proof.start_block
                );
                return false;
            }

            // Check for overlap (duplicate blocks)
            if prev_proof.end_block > curr_proof.start_block {
                debug!(
                    "Overlap detected: proof {} ends at {} but proof {} starts at {}",
                    i - 1,
                    prev_proof.end_block,
                    i,
                    curr_proof.start_block
                );
                return false;
            }
        }

        // All validation checks passed
        debug!(
            "Aggregation request validated successfully with {} consecutive range proofs",
            range_proofs.len()
        );
        true
    }

    #[cfg(feature = "agglayer")]
    pub(crate) async fn request_external_aggregation(
        &self,
        request: ExternalAggregationRequest,
    ) -> std::result::Result<ExternalAggregationResult, ExternalAggregationError> {
        let last_proven_block =
            checked_external_block_number(request.last_proven_block, "last_proven_block")?;
        checked_external_block_number(request.requested_end_block, "requested_end_block")?;
        let l1_block_number =
            checked_external_block_number(request.l1_block_number, "l1_block_number")?;

        let checkpoint_header = self
            .proof_requester
            .fetcher
            .get_l1_header(request.l1_block_number.into())
            .await
            .map_err(|error| {
                ExternalAggregationError::internal("Failed to get checkpointed L1 block", error)
            })?;
        validate_checkpoint_hash(request.l1_block_hash, checkpoint_header.hash_slow())?;

        // The SafeDB lookback bounds new ranges. Stored ranges may use a different buffer.
        let fetcher = &self.proof_requester.fetcher;
        let safe_head = fetcher
            .get_l2_safe_head_from_l1_block_number(
                request
                    .l1_block_number
                    .saturating_sub(fetcher.l1_selection.head_buffer.unwrap_or_default()),
            )
            .await
            .map_err(|error| {
                ExternalAggregationError::internal("Failed to get L2 safe head", error)
            })?;
        let end_block = request.requested_end_block.min(safe_head);
        let end_block_i64 = checked_external_block_number(end_block, "requested_end_block")?;

        if end_block_i64 <= last_proven_block {
            return Err(ExternalAggregationError::InvalidArgument(format!(
                "Requested end block ({end_block} after clamping to the safe head) must be greater than the last proven block ({})",
                request.last_proven_block
            )));
        }

        let range_proofs = self
            .proof_requester
            .db_client
            .get_consecutive_complete_range_proofs(
                last_proven_block,
                end_block_i64,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await
            .map_err(|error| {
                ExternalAggregationError::internal("Failed to fetch range proofs", error)
            })?;

        let covered =
            ranges_covered_by_checkpoint(&range_proofs, last_proven_block, l1_block_number)
                .map_err(|error| ExternalAggregationError::InvalidArgument(error.to_string()))?;
        let Some(last_range_proof) = covered.last() else {
            return Err(ExternalAggregationError::NotFound(format!(
                "No completed range proof after L2 block {last_proven_block} is ready for L1 checkpoint {l1_block_number}"
            )));
        };
        let end_block = last_range_proof.end_block;

        let mut op_request = OPSuccinctRequest::new_agg_request(
            if self.requester_config.mock { RequestMode::Mock } else { RequestMode::Real },
            last_proven_block,
            end_block,
            self.program_config.commitments.range_vkey_commitment,
            self.program_config.commitments.agg_vkey_hash,
            self.program_config.commitments.rollup_config_hash,
            self.requester_config.l1_chain_id,
            self.requester_config.l2_chain_id,
            l1_block_number,
            request.l1_block_hash,
            self.driver_config.signer.address(),
        );

        if !self.validate_aggregation_request(covered, &op_request).await {
            warn!(
                last_proven_block = request.last_proven_block,
                end_block, "Aggregation request validation failed"
            );
            return Err(ExternalAggregationError::InvalidArgument(
                "Aggregation request validation failed".to_string(),
            ));
        }
        debug!(
            start_block = op_request.start_block,
            end_block = op_request.end_block,
            "Aggregation request validated"
        );

        drop(range_proofs);
        let db = &self.proof_requester.db_client;
        // Register before spawning so the loop cannot mistake this work for an abandoned task.
        let mut tasks = self.tasks.lock().await;
        op_request.id = db.insert_request(&op_request).await.map_err(|error| {
            ExternalAggregationError::internal("Failed to save request to DB", error)
        })?;
        let row_id = op_request.id;
        let proof_requester = self.proof_requester.clone();
        let task_request = op_request.clone();
        let max_witnesses = self.requester_config.max_concurrent_witness_gen;
        let max_proofs = self.requester_config.max_concurrent_proof_requests;
        let (send, receive) = tokio::sync::oneshot::channel();
        // Keep accepted work tracked if the coordinator disconnects before the response.
        let handle = tokio::spawn(async move {
            let result =
                proof_requester.make_proof_request(task_request, max_witnesses, max_proofs).await;
            let response = match &result {
                Ok(()) => {
                    external_proof_request_id(
                        &proof_requester.db_client,
                        row_id,
                        proof_requester.mock,
                    )
                    .await
                }
                Err(error) => {
                    Err(ExternalAggregationError::internal("Failed to request proof", error))
                }
            };
            let _ = send.send(response);
            result
        });
        tasks.insert(row_id, (handle, op_request));
        drop(tasks);
        let proof_request_id = receive.await.map_err(|error| {
            ExternalAggregationError::internal("Proof task ended without a result", error)
        })??;

        Ok(ExternalAggregationResult {
            last_proven_block: request.last_proven_block,
            end_block: end_block as u64,
            proof_request_id,
        })
    }

    #[cfg(feature = "agglayer")]
    pub(crate) async fn get_external_mock_proof(
        &self,
        proof_id: i64,
    ) -> std::result::Result<Vec<u8>, ExternalAggregationError> {
        if !self.requester_config.mock {
            return Err(ExternalAggregationError::InvalidArgument(
                "GetMockProof is only available in mock mode".to_string(),
            ));
        }

        self.proof_requester
            .db_client
            .get_mock_aggregation_proof_by_request_id(
                proof_id,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await
            .map_err(|error| match error {
                sqlx::Error::RowNotFound => ExternalAggregationError::NotFound(format!(
                    "Mock aggregation proof {proof_id} was not found"
                )),
                error => ExternalAggregationError::internal("Failed to fetch mock proof", error),
            })
    }

    /// Relay all completed aggregation proofs to the contract.
    #[tracing::instrument(name = "proposer.submit_agg_proofs", skip(self))]
    async fn submit_agg_proofs(&self) -> Result<()> {
        let latest_proposed_block_number = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await?;

        // See if there is an aggregation proof that is complete for this start block. NOTE: There
        // should only be one "pending" aggregation proof at a time for a specific start block.
        let completed_agg_proof = self
            .driver_config
            .driver_db_client
            .fetch_completed_agg_proof_after_block(
                latest_proposed_block_number as i64,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        // If there are no completed aggregation proofs, do nothing.
        let completed_agg_proof = match completed_agg_proof {
            Some(proof) => proof,
            None => return Ok(()),
        };

        // Relay the aggregation proof.
        let transaction_hash = match self.relay_aggregation_proof(&completed_agg_proof).await {
            Ok(transaction_hash) => transaction_hash,
            Err(e) => {
                ValidityGauge::RelayAggProofErrorCount.increment(1.0);
                return Err(e);
            }
        };

        info!("Relayed aggregation proof. Transaction hash: {:?}", transaction_hash);

        // Update the request to status RELAYED.
        let recorded = self
            .driver_config
            .driver_db_client
            .update_request_to_relayed(
                completed_agg_proof.id,
                transaction_hash,
                self.contract_config.l2oo_address,
            )
            .await?;
        anyhow::ensure!(
            recorded,
            "Aggregation request {} changed before relay persistence",
            completed_agg_proof.id
        );

        Ok(())
    }

    /// Submit the transaction to create a validity dispute game.
    ///
    /// If the DGF address is set, use it to create a new validity dispute game that will resolve
    /// with the proof. Otherwise, propose the L2 output.
    async fn relay_aggregation_proof(
        &self,
        completed_agg_proof: &OPSuccinctRequest,
    ) -> Result<B256> {
        // Get the output at the end block of the last completed aggregation proof.
        let output = self
            .driver_config
            .fetcher
            .get_l2_output_at_block(completed_agg_proof.end_block as u64)
            .await?;

        // If the DisputeGameFactory address is set, use it to create a new validity dispute game
        // that will resolve with the proof. Note: In the DGF setting, the proof immediately
        // resolves the game. Otherwise, propose the L2 output.
        let receipt = if self.contract_config.dgf_address != Address::ZERO {
            // Validity game type: https://github.com/ethereum-optimism/optimism/blob/develop/packages/contracts-bedrock/src/dispute/lib/Types.sol#L64.
            const OP_SUCCINCT_VALIDITY_DISPUTE_GAME_TYPE: u32 = 6;

            // Get the initialization bond for the validity dispute game.
            let init_bond = self
                .contract_config
                .dgf_contract
                .initBonds(OP_SUCCINCT_VALIDITY_DISPUTE_GAME_TYPE)
                .call()
                .await?;

            let transaction_request = self
                .contract_config
                .l2oo_contract
                .dgfProposeL2Output(
                    self.requester_config.op_succinct_config_name_hash,
                    output.output_root,
                    U256::from(completed_agg_proof.end_block),
                    U256::from(completed_agg_proof.checkpointed_l1_block_number.unwrap()),
                    completed_agg_proof.proof.clone().unwrap().into(),
                    self.driver_config.signer.address(),
                )
                .value(init_bond)
                .into_transaction_request();

            self.driver_config
                .signer
                .send_transaction_request_with_timeout(
                    self.driver_config.fetcher.as_ref().rpc_config.l1_rpc.clone(),
                    transaction_request,
                    self.requester_config.tx_confirmation_timeout,
                )
                .await
                .map_err(|e| anyhow!("Failed to relay aggregation proof onchain. end_block: {}, checkpointed_l1_block_number: {}, error: {}", completed_agg_proof.end_block, completed_agg_proof.checkpointed_l1_block_number.unwrap(), e))?
        } else {
            // Propose the L2 output to the L2OutputOracle directly.
            let transaction_request = self
                .contract_config
                .l2oo_contract
                .proposeL2Output(
                    self.requester_config.op_succinct_config_name_hash,
                    output.output_root,
                    U256::from(completed_agg_proof.end_block),
                    U256::from(completed_agg_proof.checkpointed_l1_block_number.unwrap()),
                    completed_agg_proof.proof.clone().unwrap().into(),
                    self.driver_config.signer.address(),
                )
                .into_transaction_request();

            self.driver_config
                .signer
                .send_transaction_request_with_timeout(
                    self.driver_config.fetcher.as_ref().rpc_config.l1_rpc.clone(),
                    transaction_request,
                    self.requester_config.tx_confirmation_timeout,
                )
                .await?
        };

        // If the transaction reverted, log the error.
        if !receipt.status() {
            return Err(anyhow!("Transaction reverted: {:?}", receipt));
        }

        Ok(receipt.transaction_hash())
    }

    /// Validate the requester config matches the contract.
    async fn validate_contract_config(&self) -> Result<()> {
        let config_name = self.requester_config.op_succinct_config_name_hash;

        let contract_config =
            self.contract_config.l2oo_contract.opSuccinctConfigs(config_name).call().await?;

        // Extract the OpSuccinctConfig fields with meaningful names.
        let contract_agg_vkey_hash = contract_config.aggregation_vkey();
        let contract_range_vkey_commitment = contract_config.range_vkey_commitment();
        let contract_rollup_config_hash = contract_config.rollup_config_hash();

        let rollup_config_hash_match =
            contract_rollup_config_hash == self.program_config.commitments.rollup_config_hash;
        let agg_vkey_hash_match =
            contract_agg_vkey_hash == self.program_config.commitments.agg_vkey_hash;
        let range_vkey_commitment_match =
            contract_range_vkey_commitment == self.program_config.commitments.range_vkey_commitment;

        if !rollup_config_hash_match || !agg_vkey_hash_match || !range_vkey_commitment_match {
            tracing::error!(
                rollup_config_hash_match = rollup_config_hash_match,
                agg_vkey_hash_match = agg_vkey_hash_match,
                range_vkey_commitment_match = range_vkey_commitment_match,
                "Config mismatches detected."
            );

            if !rollup_config_hash_match {
                tracing::error!(
                    received = ?contract_rollup_config_hash,
                    expected = ?self.program_config.commitments.rollup_config_hash,
                    "Rollup config hash mismatch"
                );
            }

            if !agg_vkey_hash_match {
                tracing::error!(
                    received = ?contract_agg_vkey_hash,
                    expected = ?self.program_config.commitments.agg_vkey_hash,
                    "Aggregation vkey hash mismatch"
                );
            }

            if !range_vkey_commitment_match {
                tracing::error!(
                    received = ?contract_range_vkey_commitment,
                    expected = ?self.program_config.commitments.range_vkey_commitment,
                    "Range vkey commitment mismatch"
                );
            }

            return Err(anyhow::anyhow!("Config mismatches detected. Please run {{cargo run --bin config --release -- --env-file ENV_FILE}} to get the expected config for your contract."));
        }

        Ok(())
    }

    /// Set orphaned tasks to status FAILED. If a task is in the database in status Execution or
    /// WitnessGeneration but not in the tasks map, set it to status FAILED.
    async fn set_orphaned_tasks_to_failed(&self) -> Result<()> {
        let witnessgen_requests = self
            .driver_config
            .driver_db_client
            .fetch_requests_by_status(
                RequestStatus::WitnessGeneration,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        let execution_requests = self
            .driver_config
            .driver_db_client
            .fetch_requests_by_status(
                RequestStatus::Execution,
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        let requests = [witnessgen_requests, execution_requests].concat();

        // If a task is in the database in status Execution or WitnessGeneration but not in the
        // tasks map, set it to status FAILED.
        for request in requests {
            if !self.tasks.lock().await.contains_key(&request.id) {
                if self.driver_config.driver_db_client.is_request_invalidated(request.id).await? {
                    self.driver_config
                        .driver_db_client
                        .finish_invalidated_request(request.id)
                        .await?;
                } else {
                    tracing::warn!(
                        request_id = request.id,
                        request_type = ?request.req_type,
                        "Task is in the database in status Execution or WitnessGeneration but not in the tasks map, setting to status FAILED."
                    );
                    self.driver_config
                        .driver_db_client
                        .update_request_status(request.id, RequestStatus::Failed)
                        .await?;
                }
            }
        }

        Ok(())
    }

    /// Handle the ongoing witness generation and execution tasks.
    async fn handle_ongoing_tasks(&self) -> Result<()> {
        let mut tasks = self.tasks.lock().await;
        let mut completed = Vec::new();

        // Check and process completed tasks
        for (id, (handle, _)) in tasks.iter() {
            if handle.is_finished() {
                completed.push(*id);
            }
        }

        // Process completed tasks - this will properly await and drop them
        for id in completed {
            if let Some((handle, request)) = tasks.remove(&id) {
                // First await the handle to properly clean up the task.
                match handle.await {
                    Ok(result) => {
                        if let Err(e) = result {
                            warn!(
                                request_id = request.id,
                                request_type = ?request.req_type,
                                error = ?e,
                                "Task failed with error"
                            );
                            // Now safe to retry as original task is cleaned up
                            match self
                                .proof_requester
                                .handle_failed_request(
                                    request,
                                    ExecutionStatus::UnspecifiedExecutionStatus as i32,
                                )
                                .await
                            {
                                Ok(_) => {
                                    ValidityGauge::ProofRequestRetryCount.increment(1.0);
                                }
                                Err(retry_err) => {
                                    warn!(error = ?retry_err, "Failed to retry request");
                                    ValidityGauge::RetryErrorCount.increment(1.0);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            request_id = request.id,
                            request_type = ?request.req_type,
                            error = ?e,
                            "Task panicked"
                        );
                        // Now safe to retry as original task is cleaned up
                        match self
                            .proof_requester
                            .handle_failed_request(
                                request,
                                ExecutionStatus::UnspecifiedExecutionStatus as i32,
                            )
                            .await
                        {
                            Ok(_) => {
                                ValidityGauge::ProofRequestRetryCount.increment(1.0);
                            }
                            Err(retry_err) => {
                                warn!(error = ?retry_err, "Failed to retry request after panic");
                                ValidityGauge::RetryErrorCount.increment(1.0);
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Initialize the proposer by cleaning up stale requests and creating new range proof requests
    /// for the proposer with the given chain ID.
    ///
    /// This function performs several key tasks:
    /// 1. Validates that the proposer's config matches the contract
    /// 2. Deletes unrecoverable requests (UNREQUESTED, EXECUTION, WITNESS_GENERATION)
    /// 3. Cancels PROVE requests with mismatched commitment configs
    /// 4. Identifies gaps between the latest proposed block and finalized block
    /// 5. Creates new range proof requests to cover those gaps
    ///
    /// The goal is to ensure the database is in a clean state and all block ranges
    /// between the latest proposed block and finalized block have corresponding requests.
    #[tracing::instrument(name = "proposer.initialize_proposer", skip(self))]
    async fn initialize_proposer(&self) -> Result<()> {
        // Validate the requester config matches the contract.
        self.validate_contract_config()
            .await
            .context("Failed to validate the requester config matches the contract.")?;

        // Delete all requests for the same chain ID that are of status UNREQUESTED, EXECUTION or
        // WITNESS_GENERATION as they're unrecoverable.
        self.driver_config
            .driver_db_client
            .delete_all_requests_with_statuses(
                &[
                    RequestStatus::Unrequested,
                    RequestStatus::Execution,
                    RequestStatus::WitnessGeneration,
                ],
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        // Cancel all requests in PROVE state for the same chain id's that have a different
        // commitment config.
        self.driver_config
            .driver_db_client
            .cancel_prove_requests_with_different_commitment_config(
                &self.program_config.commitments,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        info!("Deleted all unrequested, execution, and witness generation requests and canceled all prove requests with different commitment configs.");

        Ok(())
    }

    /// Fetch and log the proposer metrics.
    async fn log_proposer_metrics(&self) -> Result<()> {
        // Get the latest proposed block number on the contract.
        let latest_proposed_block_number = get_latest_proposed_block_number(
            self.contract_config.l2oo_address,
            self.driver_config.fetcher.as_ref(),
        )
        .await?;

        // Get all completed range proofs from the database.
        let completed_range_proofs = self
            .driver_config
            .driver_db_client
            .fetch_completed_ranges(
                &self.program_config.commitments,
                latest_proposed_block_number as i64,
                self.requester_config.l1_chain_id,
                self.requester_config.l2_chain_id,
            )
            .await?;

        // Get the highest proven contiguous block.
        let highest_block_number =
            highest_contiguous_end(latest_proposed_block_number as i64, &completed_range_proofs)?
                .map_or(latest_proposed_block_number, |block| block as u64);

        // Fetch request counts for different statuses
        let commitments = &self.program_config.commitments;
        let l1_chain_id = self.requester_config.l1_chain_id;
        let l2_chain_id = self.requester_config.l2_chain_id;
        let db_client = &self.driver_config.driver_db_client;

        // Define statuses and their corresponding variable names
        let (
            num_unrequested_requests,
            num_prove_requests,
            num_execution_requests,
            num_witness_generation_requests,
        ) = (
            db_client
                .fetch_request_count(
                    RequestStatus::Unrequested,
                    commitments,
                    l1_chain_id,
                    l2_chain_id,
                )
                .await?,
            db_client
                .fetch_request_count(RequestStatus::Prove, commitments, l1_chain_id, l2_chain_id)
                .await?,
            db_client
                .fetch_request_count(
                    RequestStatus::Execution,
                    commitments,
                    l1_chain_id,
                    l2_chain_id,
                )
                .await?,
            db_client
                .fetch_request_count(
                    RequestStatus::WitnessGeneration,
                    commitments,
                    l1_chain_id,
                    l2_chain_id,
                )
                .await?,
        );

        // Log metrics
        info!(
            target: "proposer_metrics",
            "unrequested={num_unrequested_requests} prove={num_prove_requests} execution={num_execution_requests} witness_generation={num_witness_generation_requests} highest_contiguous_proven_block={highest_block_number} latest_proposed_block={latest_proposed_block_number}"
        );

        // Update gauges for proof counts
        ValidityGauge::CurrentUnrequestedProofs.set(num_unrequested_requests as f64);
        ValidityGauge::CurrentProvingProofs.set(num_prove_requests as f64);
        ValidityGauge::CurrentWitnessgenProofs.set(num_witness_generation_requests as f64);
        ValidityGauge::CurrentExecuteProofs.set(num_execution_requests as f64);
        ValidityGauge::HighestProvenContiguousBlock.set(highest_block_number as f64);
        ValidityGauge::LatestContractL2Block.set(latest_proposed_block_number as f64);

        // Get and set L2 block metrics.
        //
        // `L2FinalizedBlock` keeps its literal meaning — the L2 block returned by
        // `eth_getBlockByNumber("finalized")` — regardless of `L1_BLOCK_TAG`. Operators relying
        // on the existing dashboards/alerts continue to see the same number under default
        // selection (and the literal L2 finalized under non-default selection).
        //
        // `L2MaxProvableBlock` is the new gauge: the L2 block the fetcher resolves
        // under the configured L1 selection. The value diverges
        // from `L2FinalizedBlock` under non-default L1 selection (it reports the L2 safe
        // head at the configured L1 anchor).
        let fetcher = &self.proof_requester.fetcher;
        ValidityGauge::L2UnsafeHeadBlock
            .set(fetcher.get_l2_header(BlockId::latest()).await?.number as f64);
        let l2_finalized_block_number = fetcher.get_l2_header(BlockId::finalized()).await?.number;
        ValidityGauge::L2FinalizedBlock.set(l2_finalized_block_number as f64);
        let max_provable_l2_block_number = fetcher.get_max_provable_l2_block_number().await?;
        ValidityGauge::L2MaxProvableBlock.set(max_provable_l2_block_number as f64);

        // Get submission interval from contract and set gauge
        let contract_submission_interval: u64 =
            self.contract_config.l2oo_contract.submissionInterval().call().await?.try_into()?;

        let submission_interval =
            contract_submission_interval.max(self.requester_config.submission_interval);
        ValidityGauge::MinBlockToProveToAgg
            .set((latest_proposed_block_number + submission_interval) as f64);

        Ok(())
    }

    #[tracing::instrument(name = "proposer.initialize", skip(self))]
    pub async fn initialize(&self) -> Result<()> {
        // Handle the case where the proposer is being re-started and the proposer state needs to be
        // updated.
        self.initialize_proposer().await?;

        // Initialize the metrics gauges.
        ValidityGauge::init_all();

        Ok(())
    }

    #[tracing::instrument(name = "proposer.run", skip(self))]
    pub async fn run(self: Arc<Self>) -> Result<()> {
        // Loop interval in seconds.
        loop {
            // Wrap the entire loop body in a match to handle errors
            match self.run_loop_iteration().await {
                Ok(_) => {
                    // Normal sleep between iterations
                    tokio::time::sleep(Duration::from_secs(self.driver_config.loop_interval)).await;
                }
                Err(e) => {
                    // Log the error
                    tracing::error!("Error in proposer loop: {:?}", e);
                    // Update the error gauge
                    ValidityGauge::TotalErrorCount.increment(1.0);
                    // Pause for 10 seconds before restarting
                    tracing::debug!("Pausing for 10 seconds before restarting the process");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    // Run a single loop of the validity proposer.
    async fn run_loop_iteration(&self) -> Result<()> {
        // Validate the requester config matches the contract.
        self.validate_contract_config().await?;

        // Log the proposer metrics.
        self.log_proposer_metrics().await?;

        // Handle the ongoing tasks.
        self.handle_ongoing_tasks().await?;

        // Set orphaned WitnessGeneration and Execution tasks to status Failed.
        self.set_orphaned_tasks_to_failed().await?;

        // Get all proof statuses of all requests in the proving state.
        self.handle_proving_requests().await?;

        let canonicality_ready = self.reconcile_completed_range_canonicality().await?;

        if canonicality_ready {
            // Add new range requests to the database.
            self.add_new_ranges().await?;

            // Create aggregation proofs based on the completed range proofs. Checkpoints the block
            // hash associated with the aggregation proof in advance.
            if !cfg!(feature = "agglayer") {
                self.create_aggregation_proofs().await?;
            }

            // Request all unrequested proofs from the prover network.
            self.request_queued_proofs().await?;

            // Submit any aggregation proofs that are complete.
            if !cfg!(feature = "agglayer") {
                self.submit_agg_proofs().await?;
            }
        }

        // Update the chain lock.
        self.proof_requester
            .db_client
            .update_chain_lock(self.requester_config.l1_chain_id, self.requester_config.l2_chain_id)
            .await?;

        Ok(())
    }

    /// Wrap a network prover call with timeout, logging, and metrics.
    async fn network_call_with_timeout<F, T>(
        &self,
        future: F,
        operation_name: &str,
        request: &OPSuccinctRequest,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        match tokio::time::timeout(
            Duration::from_secs(self.requester_config.network_calls_timeout),
            future,
        )
        .await
        {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(network_error)) => {
                warn!(
                    request_id = request.id,
                    start_block = request.start_block,
                    end_block = request.end_block,
                    operation = operation_name,
                    error = %network_error,
                    "Network error during operation"
                );
                Err(anyhow!(
                    "Network error {} for request {} (start_block={}, end_block={}): {}",
                    operation_name,
                    request.id,
                    request.start_block,
                    request.end_block,
                    network_error
                ))
            }
            Err(_) => {
                warn!(
                    request_id = request.id,
                    start_block = request.start_block,
                    end_block = request.end_block,
                    operation = operation_name,
                    timeout_secs = self.requester_config.network_calls_timeout,
                    "Network call timeout"
                );
                ValidityGauge::NetworkCallTimeoutCount.increment(1.0);
                Err(anyhow!(
                    "Timeout after {}s {} for request {} (start_block={}, end_block={})",
                    self.requester_config.network_calls_timeout,
                    operation_name,
                    request.id,
                    request.start_block,
                    request.end_block
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "agglayer")]
    use alloy_primitives::B256;
    use sp1_sdk::network::proto::{
        base_types, types::FulfillmentStatus, GetProofRequestStatusResponse,
    };

    #[cfg(feature = "agglayer")]
    use super::{
        checked_external_block_number, ranges_covered_by_checkpoint, validate_checkpoint_hash,
        validate_external_prover_mode, ExternalAggregationError,
    };

    use super::{
        auction_timed_out, handle_terminal_proof_failure_before_request_details,
        highest_contiguous_end, select_checkpoint_block_number, OPSuccinctRequest, RequestStatus,
        RequestType,
    };

    #[cfg(feature = "agglayer")]
    #[test]
    fn external_aggregation_requires_network_proof_ids() {
        assert!(validate_external_prover_mode(false).is_ok());
        assert!(validate_external_prover_mode(true).is_err());
    }

    #[test]
    fn auction_timeout_preserves_external_coordinator_ownership() {
        let requested = FulfillmentStatus::Requested as i32;
        assert!(auction_timed_out(RequestType::Range, requested, 61, 60));
        assert_eq!(
            auction_timed_out(RequestType::Aggregation, requested, 61, 60),
            !cfg!(feature = "agglayer")
        );
        assert!(!auction_timed_out(RequestType::Range, requested, 60, 60));
        assert!(!auction_timed_out(
            RequestType::Range,
            FulfillmentStatus::Fulfilled as i32,
            61,
            60
        ));
    }

    #[cfg(feature = "agglayer")]
    #[test]
    fn external_block_numbers_must_fit_the_database() {
        assert!(matches!(
            checked_external_block_number(u64::MAX, "block"),
            Err(ExternalAggregationError::InvalidArgument(_))
        ));
    }

    #[cfg(feature = "agglayer")]
    #[test]
    fn external_checkpoint_covers_only_the_leading_ranges() {
        let range = |start, end, head| OPSuccinctRequest {
            start_block: start,
            end_block: end,
            l1_head_block_number: head,
            ..Default::default()
        };
        let ranges =
            [range(100, 110, Some(70)), range(110, 120, Some(90)), range(120, 130, Some(75))];
        assert!(ranges_covered_by_checkpoint(&ranges, 100, 69).unwrap().is_empty());
        assert_eq!(ranges_covered_by_checkpoint(&ranges, 100, 80).unwrap().len(), 1);
        assert_eq!(ranges_covered_by_checkpoint(&ranges, 100, 90).unwrap().len(), 3);
        let legacy = [range(100, 110, Some(70)), range(110, 120, None), range(120, 130, Some(75))];
        assert_eq!(ranges_covered_by_checkpoint(&legacy, 100, 90).unwrap().len(), 1);

        // The database returns only completed ranges. The middle proof is still pending.
        let completed = [range(100, 110, Some(70)), range(120, 130, Some(75))];
        let covered = ranges_covered_by_checkpoint(&completed, 100, 90).unwrap();
        assert_eq!(covered.last().unwrap().end_block, 110);
        assert!(ranges_covered_by_checkpoint(&completed[1..], 110, 90).unwrap().is_empty());
    }

    #[cfg(feature = "agglayer")]
    #[test]
    fn external_checkpoint_hash_must_match_the_requested_number() {
        assert!(validate_checkpoint_hash(B256::ZERO, B256::ZERO).is_ok());
        assert!(matches!(
            validate_checkpoint_hash(B256::ZERO, B256::repeat_byte(1)),
            Err(ExternalAggregationError::InvalidArgument(_))
        ));
    }

    #[test]
    fn checkpoint_falls_back_to_safe_when_no_batch_max() {
        assert_eq!(select_checkpoint_block_number(100, None), 100);
    }

    #[test]
    fn checkpoint_uses_safe_when_batch_max_at_or_below_safe() {
        assert_eq!(select_checkpoint_block_number(100, Some(80)), 100);
        assert_eq!(select_checkpoint_block_number(100, Some(100)), 100);
    }

    #[test]
    fn checkpoint_floors_at_batch_max_when_above_safe() {
        assert_eq!(select_checkpoint_block_number(100, Some(150)), 150);
    }

    #[test]
    fn contiguous_ranges_must_begin_at_expected_start() {
        assert_eq!(highest_contiguous_end(100, &[(200, 300), (300, 400)]).unwrap(), None);
        assert_eq!(
            highest_contiguous_end(100, &[(100, 200), (200, 300), (400, 500)]).unwrap(),
            Some(300)
        );
    }

    #[test]
    fn contiguous_ranges_reject_overlap() {
        let error = highest_contiguous_end(100, &[(100, 200), (150, 250)]).unwrap_err();
        assert!(error.to_string().contains("overlaps"));
    }

    #[test]
    fn contiguous_ranges_reject_empty_range() {
        let error = highest_contiguous_end(100, &[(100, 100)]).unwrap_err();
        assert!(error.to_string().contains("empty or reversed"));
    }

    #[tokio::test]
    async fn unfulfillable_status_is_handled_before_request_details() {
        let request = OPSuccinctRequest {
            id: 496,
            status: RequestStatus::Prove,
            req_type: RequestType::Range,
            start_block: 2_433_375,
            end_block: 2_433_675,
            ..Default::default()
        };
        let status =
            GetProofRequestStatusResponse::Base(base_types::GetProofRequestStatusResponse {
                fulfillment_status: FulfillmentStatus::Unfulfillable as i32,
                deadline: u64::MAX,
                ..Default::default()
            });
        let failure_calls = AtomicUsize::new(0);
        let details_requests = AtomicUsize::new(0);
        let failure_calls_for_handler = &failure_calls;

        let request_details = async {
            details_requests.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>(anyhow::anyhow!("proof request details timed out"))
        };
        let result = handle_terminal_proof_failure_before_request_details(
            request,
            &status,
            0,
            |failed_request, _| async move {
                assert_eq!(failed_request.id, 496);
                assert_eq!(failed_request.start_block, 2_433_375);
                assert_eq!(failed_request.end_block, 2_433_675);
                failure_calls_for_handler.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
            request_details,
        )
        .await
        .unwrap();

        assert!(result.is_none());
        assert_eq!(failure_calls.load(Ordering::Relaxed), 1);
        assert_eq!(details_requests.load(Ordering::Relaxed), 0);
    }
}
