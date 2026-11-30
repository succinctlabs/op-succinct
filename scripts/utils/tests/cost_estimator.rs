//! Exercise the cost estimator binary against the local Sysgo nodes.

use std::{fs, process::Command};

use alloy_primitives::B256;
use anyhow::Result;
use op_succinct_host_utils::{
    fetcher::OPSuccinctDataFetcher,
    witness_cache::{get_cache_dir, get_stdin_cache_path},
};
use sp1_sdk::SP1Stdin;

fn estimator_workspace() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    // Isolate the cache and execution report from other commands and test runs.
    fs::write(
        dir.path().join("Cargo.toml"),
        r#"[package]
name = "cost-estimator-fixture"
version = "0.0.0"
[workspace]
[lib]
path = "lib.rs"
"#,
    )?;
    fs::write(dir.path().join("lib.rs"), "")?;
    Ok(dir)
}

#[tokio::test]
async fn explicit_head_ignores_invalid_head_settings() -> Result<()> {
    let dir = estimator_workspace()?;
    let fetcher = OPSuccinctDataFetcher::new();
    let head = fetcher.get_l1_header(alloy_eips::BlockId::finalized()).await?.hash_slow();
    let chain_id = fetcher.get_l2_chain_id().await?;
    let cache_dir = dir.path().join(get_cache_dir(chain_id));
    fs::create_dir_all(&cache_dir)?;
    // A hit on either older entry would execute this invalid guest input.
    let mut invalid = SP1Stdin::new();
    invalid.write_slice(&[]);
    let bytes = bincode::serialize(&invalid)?;
    fs::write(cache_dir.join("1-2-stdin.bin"), &bytes)?;
    fs::write(dir.path().join(get_stdin_cache_path(chain_id, 1, 2, B256::ZERO)), &bytes)?;

    let output = Command::new(env!("CARGO_BIN_EXE_cost-estimator"))
        .current_dir(dir.path())
        .args(["--start", "1", "--end", "2", "--no-safe-head-split", "--cache", "--l1-head"])
        .arg(head.to_string())
        .env("L1_HEAD_BUFFER", "abc")
        .env("L1_BLOCK_TAG", "invalid")
        .env("L1_CONFIRMATIONS", "invalid")
        .output()?;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(dir.path().join(get_stdin_cache_path(chain_id, 1, 2, head)).is_file());
    assert!(dir.path().join(format!("execution-reports/{chain_id}/1-2-report.csv")).is_file());
    Ok(())
}

#[tokio::test]
async fn cost_estimator_rejects_invalid_cached_witness() -> Result<()> {
    let fetcher = OPSuccinctDataFetcher::new();
    let chain_id = fetcher.get_l2_chain_id().await?;
    let dir = estimator_workspace()?;
    let cache_dir = dir.path().join(get_cache_dir(chain_id));
    fs::create_dir_all(&cache_dir)?;
    let mut stdin = SP1Stdin::new();
    stdin.write_slice(&[]);
    let head = fetcher.get_l1_header(alloy_eips::BlockId::finalized()).await?.hash_slow();
    fs::write(
        dir.path().join(get_stdin_cache_path(chain_id, 1, 6, head)),
        bincode::serialize(&stdin)?,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_cost-estimator"))
        .current_dir(dir.path())
        .args(["--start", "1", "--end", "6", "--no-safe-head-split", "--cache", "--l1-head"])
        .arg(head.to_string())
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Failed to deserialize witness data"), "{stderr}");
    assert!(!output.status.success(), "Estimator accepted a panicking guest: {stderr}");
    assert!(stderr.contains("Range program exited with code 1"), "{stderr}");
    Ok(())
}
