use std::{env, str::FromStr};

use alloy_primitives::Address;
#[cfg(feature = "agglayer")]
use anyhow::Context;
use anyhow::Result;
use op_succinct_host_utils::{
    fetcher::get_rpc_concurrency_from_env, network::parse_fulfillment_strategy,
};
use op_succinct_signer_utils::SignerLock;
use reqwest::Url;
use sp1_sdk::{network::FulfillmentStrategy, SP1ProofMode};

#[derive(Debug, Clone)]
pub struct EnvironmentConfig {
    pub db_url: String,
    pub metrics_port: u16,
    pub l1_rpc: Url,
    pub signer: SignerLock,
    pub loop_interval: u64,
    pub range_proof_strategy: FulfillmentStrategy,
    pub agg_proof_strategy: FulfillmentStrategy,
    pub agg_proof_mode: SP1ProofMode,
    pub l2oo_address: Address,
    pub dgf_address: Address,
    pub evm_gas_limit: u64,
    pub range_proof_interval: u64,
    pub rpc_concurrency: usize,
    pub max_concurrent_witness_gen: u64,
    pub max_concurrent_proof_requests: u64,
    pub submission_interval: u64,
    pub mock: bool,
    pub safe_db_fallback: bool,
    pub op_succinct_config_name: String,
    #[cfg(feature = "agglayer")]
    pub grpc_addr: std::net::SocketAddr,
    pub use_kms_requester: bool,
    pub max_price_per_pgu: u64,
    pub proving_timeout: u64,
    pub network_calls_timeout: u64,
    pub range_cycle_limit: u64,
    pub range_gas_limit: u64,
    pub agg_cycle_limit: u64,
    pub agg_gas_limit: u64,
    pub whitelist: Option<Vec<Address>>,
    pub private_stdin: bool,
    pub min_auction_period: u64,
    pub auction_timeout: u64,
    pub tx_confirmation_timeout: u64,
}

/// Helper function to get environment variables with a default value and parse them.
fn get_env_var<T>(key: &str, default: Option<T>) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Debug,
{
    match env::var(key) {
        Ok(value) => {
            value.parse::<T>().map_err(|e| anyhow::anyhow!("Failed to parse {}: {:?}", key, e))
        }
        Err(_) => match default {
            Some(default_val) => Ok(default_val),
            None => anyhow::bail!("{} is not set", key),
        },
    }
}

/// Helper function to parse a comma-separated list of addresses
fn parse_whitelist(whitelist_str: &str) -> Result<Option<Vec<Address>>> {
    if whitelist_str.is_empty() {
        return Ok(None);
    }

    let addresses: Result<Vec<Address>> = whitelist_str
        .split(',')
        .map(|addr_str| {
            let addr_str = addr_str.trim().trim_start_matches("0x");
            // Add 0x prefix since addresses are provided without it
            let addr_with_prefix = format!("0x{}", addr_str);
            Address::from_str(&addr_with_prefix)
                .map_err(|e| anyhow::anyhow!("Failed to parse address '{}': {:?}", addr_str, e))
        })
        .collect();

    addresses.map(|addrs| if addrs.is_empty() { None } else { Some(addrs) })
}

// 1 minute default loop interval.
const DEFAULT_LOOP_INTERVAL: u64 = 60;

fn parse_agg_proof_mode(value: &str, allow_compressed: bool) -> Result<SP1ProofMode> {
    match value.to_lowercase().as_str() {
        "plonk" => Ok(SP1ProofMode::Plonk),
        "groth16" => Ok(SP1ProofMode::Groth16),
        "compressed" if allow_compressed => Ok(SP1ProofMode::Compressed),
        "compressed" => {
            anyhow::bail!("AGG_PROOF_MODE=compressed requires a build with the `agglayer` feature")
        }
        _ => anyhow::bail!("Invalid AGG_PROOF_MODE: {value}"),
    }
}

#[cfg(feature = "agglayer")]
fn parse_grpc_addr(value: Option<&str>) -> Result<std::net::SocketAddr> {
    value
        .context("GRPC_ADDRESS is required in builds with the `agglayer` feature")?
        .parse()
        .context("Failed to parse GRPC_ADDRESS")
}

/// Read proposer environment variables and return a config.
///
/// Signer address and signer URL take precedence over private key.
pub async fn read_proposer_env() -> Result<EnvironmentConfig> {
    let signer = SignerLock::from_env().await?;

    // Parse strategy values
    let range_proof_strategy = parse_fulfillment_strategy(get_env_var(
        "RANGE_PROOF_STRATEGY",
        Some("reserved".to_string()),
    )?)?;
    let agg_proof_strategy = parse_fulfillment_strategy(get_env_var(
        "AGG_PROOF_STRATEGY",
        Some("reserved".to_string()),
    )?)?;

    // Parse proof mode
    let agg_proof_mode = parse_agg_proof_mode(
        &get_env_var("AGG_PROOF_MODE", Some("plonk".to_string()))?,
        cfg!(feature = "agglayer"),
    )?;

    // Optional loop interval
    let loop_interval = get_env_var("LOOP_INTERVAL", Some(DEFAULT_LOOP_INTERVAL))?;

    let config = EnvironmentConfig {
        metrics_port: get_env_var("METRICS_PORT", Some(8080))?,
        l1_rpc: get_env_var("L1_RPC", None)?,
        signer,
        db_url: get_env_var("DATABASE_URL", None)?,
        range_proof_strategy,
        agg_proof_strategy,
        agg_proof_mode,
        l2oo_address: get_env_var("L2OO_ADDRESS", Some(Address::ZERO))?,
        dgf_address: get_env_var("DGF_ADDRESS", Some(Address::ZERO))?,
        evm_gas_limit: get_env_var("RANGE_PROOF_EVM_GAS_LIMIT", Some(0))?,
        range_proof_interval: get_env_var("RANGE_PROOF_INTERVAL", Some(1800))?,
        rpc_concurrency: get_rpc_concurrency_from_env(),
        max_concurrent_witness_gen: get_env_var("MAX_CONCURRENT_WITNESS_GEN", Some(1))?,
        max_concurrent_proof_requests: get_env_var("MAX_CONCURRENT_PROOF_REQUESTS", Some(1))?,
        submission_interval: get_env_var("SUBMISSION_INTERVAL", Some(1800))?,
        mock: get_env_var("OP_SUCCINCT_MOCK", Some(false))?,
        loop_interval,
        safe_db_fallback: get_env_var("SAFE_DB_FALLBACK", Some(false))?,
        op_succinct_config_name: get_env_var(
            "OP_SUCCINCT_CONFIG_NAME",
            Some("opsuccinct_genesis".to_string()),
        )?,
        #[cfg(feature = "agglayer")]
        grpc_addr: parse_grpc_addr(env::var("GRPC_ADDRESS").ok().as_deref())?,
        use_kms_requester: get_env_var("USE_KMS_REQUESTER", Some(false))?,
        max_price_per_pgu: get_env_var("MAX_PRICE_PER_PGU", Some(300_000_000))?, /* 0.3 PROVE per billion PGU */
        proving_timeout: get_env_var("PROVING_TIMEOUT", Some(14400))?,           // 4 hours
        network_calls_timeout: get_env_var("NETWORK_CALLS_TIMEOUT", Some(15))?,  // 15 seconds
        range_cycle_limit: get_env_var("RANGE_CYCLE_LIMIT", Some(1_000_000_000_000))?, // 1 trillion
        range_gas_limit: get_env_var("RANGE_GAS_LIMIT", Some(1_000_000_000_000))?, // 1 trillion
        agg_cycle_limit: get_env_var("AGG_CYCLE_LIMIT", Some(1_000_000_000_000))?, // 1 trillion
        agg_gas_limit: get_env_var("AGG_GAS_LIMIT", Some(1_000_000_000_000))?,   // 1 trillion
        whitelist: parse_whitelist(&get_env_var("WHITELIST", Some("".to_string()))?)?,
        private_stdin: get_env_var("PRIVATE_STDIN", Some(false))?,
        min_auction_period: get_env_var("MIN_AUCTION_PERIOD", Some(1))?,
        auction_timeout: get_env_var("AUCTION_TIMEOUT", Some(60))?, // 1 minute
        tx_confirmation_timeout: get_env_var("TX_CONFIRMATION_TIMEOUT", Some(60))?,
    };

    Ok(config)
}

#[cfg(all(test, feature = "agglayer"))]
mod tests {
    use super::{parse_agg_proof_mode, parse_grpc_addr};
    use sp1_sdk::SP1ProofMode;

    #[test]
    fn validates_aggregation_proof_mode() {
        assert!(matches!(parse_agg_proof_mode("plonk", false), Ok(SP1ProofMode::Plonk)));
        assert!(matches!(parse_agg_proof_mode("groth16", false), Ok(SP1ProofMode::Groth16)));
        assert!(parse_agg_proof_mode("compressed", false).is_err());
        assert!(matches!(parse_agg_proof_mode("compressed", true), Ok(SP1ProofMode::Compressed)));
        assert!(parse_agg_proof_mode("unknown", true).is_err());
    }

    #[test]
    fn requires_valid_grpc_address() {
        assert!(parse_grpc_addr(None).is_err());
        assert!(parse_grpc_addr(Some("not-an-address")).is_err());
        assert_eq!(
            parse_grpc_addr(Some("127.0.0.1:8443")).unwrap(),
            "127.0.0.1:8443".parse::<std::net::SocketAddr>().unwrap()
        );
    }
}
