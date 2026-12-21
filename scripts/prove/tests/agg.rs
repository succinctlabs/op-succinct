//! Check the aggregation CLI without sending proof requests.

use std::process::Command;

#[test]
fn invalid_aggregation_mode_fails_before_rpc_setup() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_agg"))
        .current_dir(dir.path())
        .env_clear()
        .env("AGG_PROOF_MODE", "groth61")
        .args(["-p", "1-2", "--prover", "0x0000000000000000000000000000000000000001", "--prove"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid AGG_PROOF_MODE 'groth61'"), "{stderr}");
}
