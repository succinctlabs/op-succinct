use std::{env, path::PathBuf, str::FromStr, sync::Arc};

use alloy_eips::BlockId;
use alloy_network::EthereumWallet;
use alloy_node_bindings::Anvil;
use alloy_primitives::{Address, U256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolValue;
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use fault_proof::contract::{
    AnchorStateRegistry, DisputeGameFactory, OPSuccinctFaultDisputeGame, ProposalStatus,
};
use op_succinct_client_utils::boot::BootInfoStruct;
use op_succinct_host_utils::{
    fetcher::OPSuccinctDataFetcher,
    get_agg_proof_stdin,
    host::OPSuccinctHost,
    network::{
        build_network_prover, determine_network_mode, get_network_signer,
        parse_fulfillment_strategy,
    },
    proof_cache::{save_agg_proof, save_range_proof},
    witness_generation::WitnessGenerator,
};
use op_succinct_proof_utils::{initialize_host, network_agg_proof, network_range_proof};
use sp1_sdk::{utils, SP1ProofMode};
use tracing::info;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The environment file path.
    #[arg(long, default_value = ".env.preflight")]
    env_file: PathBuf,
}

/// Search backwards because a factory can register multiple implementations for a game type.
async fn implementation_block(
    factory_address: Address,
    provider: Arc<impl Provider + 'static>,
    game_type: u32,
) -> Result<u64> {
    if let Some(block) = env::var("SET_IMPL_BLOCK").ok().filter(|s| !s.trim().is_empty()) {
        return block.parse().context("SET_IMPL_BLOCK must be an L1 block number");
    }

    let chunk_size = env::var("CHUNK_SIZE")
        .ok()
        .map(|val| val.trim().parse::<u64>().context("CHUNK_SIZE must be a valid u64"))
        .transpose()?
        .unwrap_or(100_000);
    ensure!(chunk_size > 0, "CHUNK_SIZE must be greater than 0");

    let mut end = provider.get_block_number().await?;
    let factory = DisputeGameFactory::new(factory_address, provider);
    loop {
        // Both ends of an eth_getLogs range are inclusive.
        let start = end.saturating_sub(chunk_size - 1);
        let logs = factory
            .ImplementationSet_filter()
            .topic2(U256::from(game_type))
            .from_block(start)
            .to_block(end)
            .query()
            .await?;
        if let Some((_, log)) = logs.last() {
            return log.block_number.context("ImplementationSet event has no block number");
        }
        if start == 0 {
            bail!("No ImplementationSet event found for game type {game_type}");
        }
        end = start - 1;
    }
}

fn fork_block_number(implementation: u64, finalized: u64) -> Result<u64> {
    let fork = implementation.checked_add(1).context("Implementation block number overflow")?;
    ensure!(fork < finalized, "Fork block {fork} must precede finalized L1 block {finalized}");
    Ok(fork)
}

fn aggregation_mode(value: Option<&str>) -> Result<SP1ProofMode> {
    let mode = value.filter(|s| !s.trim().is_empty()).unwrap_or("plonk");
    match mode.to_ascii_lowercase().as_str() {
        "groth16" => Ok(SP1ProofMode::Groth16),
        "plonk" => Ok(SP1ProofMode::Plonk),
        _ => bail!("Invalid AGG_PROOF_MODE '{mode}'. Expected 'plonk' or 'groth16'"),
    }
}

/// Prove one range and aggregate it for the account that calls prove on the fork.
async fn prove_game(
    fetcher: Arc<OPSuccinctDataFetcher>,
    start: u64,
    end: u64,
    fork: u64,
    prover_address: Address,
) -> Result<(BootInfoStruct, Vec<u8>)> {
    // Validate both requests before submitting a paid range proof.
    let range_strategy = parse_fulfillment_strategy(env::var("RANGE_PROOF_STRATEGY")?)?;
    let agg_strategy = parse_fulfillment_strategy(env::var("AGG_PROOF_STRATEGY")?)?;
    let mode = aggregation_mode(env::var("AGG_PROOF_MODE").ok().as_deref())?;
    let network = determine_network_mode(range_strategy, agg_strategy)?;
    let kms = env::var("USE_KMS_REQUESTER")
        .unwrap_or_else(|_| "false".to_string())
        .parse::<bool>()
        .context("USE_KMS_REQUESTER must be true or false")?;
    // This command always requests real proofs. Do not use the mock signer's default key.
    env::var("NETWORK_PRIVATE_KEY").context("NETWORK_PRIVATE_KEY is required for preflight")?;
    let prover = build_network_prover(network, get_network_signer(kms).await?).await?;

    let chain_id = fetcher.get_l2_chain_id().await?;
    let header = fetcher.get_l1_header(fork.into()).await?;
    let l1_head = header.hash_slow();
    let host = initialize_host(fetcher);
    let args = host.fetch(start, end, Some(l1_head), false).await?;
    let witness = host.run(&args).await?;
    let stdin = host.witness_generator().get_sp1_stdin(witness)?;
    let (mut range, range_vk) = network_range_proof(&prover, range_strategy, stdin).await?;
    let path = save_range_proof(chain_id, start, end, &range)?;
    info!("Range proof saved to {}", path.display());

    let boot: BootInfoStruct = range.public_values.read();
    ensure!(boot.l1Head == l1_head, "Range proof L1 head differs from the fork");
    ensure!(boot.l2BlockNumber == end, "Range proof ends at the wrong L2 block");
    let stdin = get_agg_proof_stdin(
        vec![range.proof],
        vec![boot.clone()],
        vec![header],
        &range_vk,
        l1_head,
        prover_address,
    )?;
    let agg = network_agg_proof(&prover, agg_strategy, mode, stdin).await?;
    let path = save_agg_proof(chain_id, "agg", &agg)?;
    info!("Aggregation proof saved to {}", path.display());
    Ok((boot, agg.bytes()))
}

/// Check the deployed fault dispute game on a local L1 fork.
#[tokio::main]
async fn main() -> Result<()> {
    utils::setup_logger();
    let args = Args::parse();
    dotenv::from_path(&args.env_file)
        .with_context(|| format!("Failed to load {}", args.env_file.display()))?;

    let wallet = PrivateKeySigner::from_str(env::var("PRIVATE_KEY")?.as_str())
        .context("failed to parse private key")?;
    let registry_address = env::var("ANCHOR_STATE_REGISTRY_ADDRESS")?
        .parse::<Address>()
        .context("Invalid ANCHOR_STATE_REGISTRY_ADDRESS")?;
    let factory_address =
        env::var("FACTORY_ADDRESS")?.parse::<Address>().context("Invalid FACTORY_ADDRESS")?;
    let game_type = env::var("GAME_TYPE")?.parse::<u32>().context("Invalid GAME_TYPE")?;

    let fetcher = Arc::new(OPSuccinctDataFetcher::new_with_rollup_config().await?);
    let registry = AnchorStateRegistry::new(registry_address, fetcher.l1_provider.clone());
    let anchor = registry.getAnchorRoot().call().await?._1;
    let start = u64::try_from(anchor).context("Anchor L2 block exceeds u64")?;
    let end = start.checked_add(10).context("L2 block number overflow")?;
    fetcher.get_l1_head(end, false).await.context("Failed to fetch safe L1 head")?;

    // The implementation can be newer than the safe L1 head for the selected L2 range.
    let finalized = fetcher.get_l1_header(BlockId::finalized()).await?;
    let implementation =
        implementation_block(factory_address, fetcher.l1_provider.clone(), game_type).await?;
    let fork = fork_block_number(implementation, finalized.number)?;
    info!("Proving L2 blocks ({start}, {end}] at L1 block {fork}");
    let (boot, proof) = prove_game(fetcher.clone(), start, end, fork, wallet.address()).await?;

    let anvil = Anvil::new().fork(fetcher.rpc_config.l1_rpc.as_str()).fork_block_number(fork);
    check_game(anvil, wallet, factory_address, game_type, boot, proof).await?;
    info!("Successfully completed preflight check");
    Ok(())
}

async fn check_game(
    anvil: Anvil,
    wallet: PrivateKeySigner,
    factory_address: Address,
    game_type: u32,
    boot: BootInfoStruct,
    proof: Vec<u8>,
) -> Result<()> {
    // Mine creation in the first block after the fork so the game uses the proof's L1 head.
    let anvil = anvil.args(["--no-mining"]).try_spawn()?;
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(wallet))
        .connect_http(anvil.endpoint_url());
    let factory = DisputeGameFactory::new(factory_address, provider.clone());
    let bond = factory.initBonds(game_type).call().await?;
    let extra_data = (U256::from(boot.l2BlockNumber), u32::MAX).abi_encode_packed();
    let tx =
        factory.create(game_type, boot.l2PostRoot, extra_data.into()).value(bond).send().await?;
    let _: String = provider.client().request("evm_mine", Vec::<serde_json::Value>::new()).await?;
    let receipt = tx.get_receipt().await?;
    ensure!(receipt.status(), "Game creation reverted on the fork");
    let created = receipt
        .decoded_log::<DisputeGameFactory::DisputeGameCreated>()
        .context("Missing DisputeGameCreated event")?;
    let game = OPSuccinctFaultDisputeGame::new(created.disputeProxy, provider.clone());
    let game_head = game.l1Head().call().await?;
    ensure!(
        game_head == boot.l1Head,
        "Game expects L1 head {game_head}, proof uses {}",
        boot.l1Head
    );

    let tx = game.prove(proof.into()).send().await?;
    let _: String = provider.client().request("evm_mine", Vec::<serde_json::Value>::new()).await?;
    let receipt = tx.get_receipt().await?;
    ensure!(receipt.status(), "Proof submission reverted on the fork");
    let status = game.claimData().call().await?.status;
    ensure!(
        status == ProposalStatus::UnchallengedAndValidProofProvided,
        "Unexpected claim status {status:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_uses_the_first_block_after_registration_and_requires_finality() {
        assert_eq!(fork_block_number(100, 102).unwrap(), 101);
        assert!(fork_block_number(100, 101).is_err());
        assert!(fork_block_number(100, 99).is_err());
        assert!(fork_block_number(u64::MAX, u64::MAX).is_err());
    }

    #[test]
    fn only_onchain_proof_modes_are_valid_for_preflight() {
        for value in [None, Some(""), Some("  "), Some("PLONK")] {
            assert!(matches!(aggregation_mode(value), Ok(SP1ProofMode::Plonk)));
        }
        assert!(matches!(aggregation_mode(Some("Groth16")), Ok(SP1ProofMode::Groth16)));
        assert!(aggregation_mode(Some("compressed")).is_err());
        assert!(aggregation_mode(Some("plonkk")).is_err());
    }
}
