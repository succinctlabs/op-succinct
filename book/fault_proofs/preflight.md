# Pre-Flight Validation

After you deploy the contracts, run `preflight` to check the game configuration before the mainnet upgrade.

## What Does Pre-Flight Validate?

`preflight` checks that the deployed game accepts a proof for the 10 L2 blocks after the anchor.
It creates the game and submits the proof only on a local Anvil fork of L1.

**Proof requests can incur charges.** Each run requests new range and aggregation proofs from the Succinct Prover Network before Anvil starts.

## Prerequisites

- A deployed `AnchorStateRegistry` and a game implementation registered in `DisputeGameFactory`
- Anvil on your `PATH`
- L1 and L2 RPC endpoints with access to historical state
- An op-node with [SafeDB enabled](./best_practices.md#safedb-configuration). The preflight check disables the timestamp fallback.
- Succinct Prover Network access

## Required Environment Variables

Create a `.env.preflight` file in the **repository root** with the following variables.

### Contract Configuration
```bash
# Address of the game's AnchorStateRegistry on L1
ANCHOR_STATE_REGISTRY_ADDRESS=

# Address of the DisputeGameFactory contract on L1
FACTORY_ADDRESS=

# Use the game type registered in the factory.
GAME_TYPE=42

# To skip the log search, set the L1 block where the factory last set this game's implementation.
# SET_IMPL_BLOCK=<L1_BLOCK_NUMBER>

# Reduce the search range if your RPC provider limits log queries.
# CHUNK_SIZE=100000
```

By default, `preflight` finds the latest `ImplementationSet` event for `GAME_TYPE`.
It uses the next L1 block as both the proof's L1 head and the Anvil fork block.
Wait until the finalized L1 block number is greater than the fork block number.

The script reads the current L2 anchor block from `AnchorStateRegistry.getAnchorRoot()` on L1.
Check that the anchor at the fork block matches the current anchor.
The L1 data at that block must cover all 10 L2 blocks after the anchor.

### Signing Configuration
```bash
# The signer must have permission to propose and enough ETH for the bond and gas at the fork block.
PRIVATE_KEY=0x...
```

### Network Configuration
```bash
# L1 RPC endpoint (used for Anvil fork during validation)
L1_RPC=<YOUR_L1_RPC>

# The host requires an L1 beacon endpoint even for ranges without blobs.
L1_BEACON_RPC=<YOUR_L1_BEACON_RPC>

# L2 RPC endpoint
L2_RPC=<YOUR_L2_RPC>

# op-node RPC endpoint with optimism_outputAtBlock and optimism_safeHeadAtL1Block
L2_NODE_RPC=<YOUR_L2_NODE_RPC>
```

### Prover Configuration
```bash
# Range proof fulfillment strategy
# Options: "reserved", "hosted", "auction"
# - reserved: Use SP1 Network Reserved mode (requires reserved capacity)
# - hosted: Use SP1 Network Hosted mode (managed by SP1)
# - auction: Use SP1 Network Auction mode (open competitive bidding)
RANGE_PROOF_STRATEGY=auction

# Aggregation proof fulfillment strategy
# Options: "reserved", "hosted", "auction"
# Compatibility rules:
# - If RANGE_PROOF_STRATEGY is "auction", this must also be "auction"
# - If RANGE_PROOF_STRATEGY is "reserved" or "hosted", this can be either "reserved" or "hosted"
AGG_PROOF_STRATEGY=auction

# Optional: aggregation proof mode ("plonk" default or "groth16")
# Note: Changing the proof mode requires the corresponding SP1 verifier contract
# address to be set in your deployment.
# AGG_PROOF_MODE=plonk

# Set to 'true' to use AWS KMS for key management (requires KMS configuration).
# Set to 'false' to use a local private key (requires NETWORK_PRIVATE_KEY below).
# Optional; defaults to 'false' if omitted.
# USE_KMS_REQUESTER=false

# SP1 network prover private key (required when USE_KMS_REQUESTER=false)
# When USE_KMS_REQUESTER=true, this should be an AWS KMS key ARN instead
NETWORK_PRIVATE_KEY=0x...
```

If your endpoint requires [mutual TLS](../advanced/prover-network.md#mutual-tls-client-authentication), set both `NETWORK_MTLS_CERT_PATH` and `NETWORK_MTLS_KEY_PATH`.

## Running Pre-Flight Validation

Run the script from the **repository root**.

```bash
RUST_LOG=info cargo run --release --bin preflight
```

```admonish note
For AltDA, set `ALTDA_SERVER_URL` in your environment file.
Add `--features altda` after `--bin preflight` and before the `--` separator if present.
```

The script reads `.env.preflight` by default. Use `--env-file` to select a different file.

```bash
RUST_LOG=info cargo run --release --bin preflight -- --env-file .env.custom
```

Look for `Successfully completed preflight check` in the log.
The script prints this message after the game reports `UnchallengedAndValidProofProvided`.

The script saves both proofs before it checks the game.

- `data/{CHAIN_ID}/proofs/range/{L2_START_BLOCK}-{L2_END_BLOCK}.bin`
- `data/{CHAIN_ID}/proofs/agg/agg.bin`
