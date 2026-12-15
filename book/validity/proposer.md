# Proposer

The `op-succinct` service monitors the state of the L2 chain, requests proofs from the [Succinct Prover Network](https://docs.succinct.xyz/docs/sp1/prover-network/intro) and submits them to the L1.

## RPC Requirements

Confirm that your RPC's have all of the required endpoints as specified in the [prerequisites](../advanced/node-setup.md#required-accessible-endpoints) section.

## Hardware Requirements

We recommend the following hardware configuration for the default `op-succinct` validity service (1 concurrent proof request & 1 concurrent witness generation thread):

Using the docker compose file:

- Full `op-succinct` service: 2 vCPUs, 4GB RAM.
- Mock `op-succinct` service: 2 vCPUs, 8GB RAM. Increased memory because the machine is executing the proofs locally.

Depending on the number of concurrent requests you want to run, you may need to increase the number of vCPUs and memory allocated to the `op-succinct` container.

## Environment Setup

Make sure to include *all* of the required environment variables in the `.env` file.

Before starting the proposer, ensure you have deployed the relevant contracts and have the address of the proxy contract ready. Follow the steps in the [Environment Variables](./contracts/environment.md) section.

### Required Environment Variables

| Parameter | Description |
|-----------|-------------|
| `L1_RPC` | L1 Archive Node. |
| `L2_RPC` | L2 Execution Node (`op-geth`). |
| `L2_NODE_RPC` | L2 Rollup Node (`op-node`). |
| `NETWORK_PRIVATE_KEY` | Private key for the Succinct Prover Network. See the [Succinct Prover Network Quickstart](https://docs.succinct.xyz/docs/sp1/prover-network/quickstart) for setup instructions. |
| `L2OO_ADDRESS` | Address of the `OPSuccinctL2OutputOracle` contract. |
| `PRIVATE_KEY` | Private key for the account that will be posting output roots to L1. |

### Optional Environment Variables

| Parameter | Description |
|-----------|-------------|
| `L1_BEACON_RPC` | L1 Consensus (Beacon) Node. Could be required for integrations that access consensus-layer data. |
| `NETWORK_RPC_URL` | Default: `https://rpc.production.succinct.xyz`. RPC URL for the Succinct Prover Network. |
| `NETWORK_MTLS_CERT_PATH`, `NETWORK_MTLS_KEY_PATH` | Client identity paths for an mTLS endpoint. See [Prover Network Connection](../advanced/prover-network.md#mutual-tls-client-authentication). |
| `DATABASE_URL` | Default: `postgres://op-succinct@postgres:5432/op-succinct`. The address of a Postgres database for storing the intermediate proposer state. |
| `L1_CONFIG_DIR` | Default: `<project-root>/configs/L1`. The directory containing the L1 chain configuration files. |
| `L2_CONFIG_DIR` | Default: `<project-root>/configs/L2`. Directory containing L2 chain configuration files. On first run, the rollup config is fetched from the node RPC and cached here. On subsequent runs, the cached file is used. Delete the cached file and restart to force a refresh (e.g., after a hardfork activates). |
| `DGF_ADDRESS` | Address of the `DisputeGameFactory` contract. Note: If set, the proposer will create a dispute game with the DisputeGameFactory, rather than the `OPSuccinctL2OutputOracle`. Compatible with `OptimismPortal2`. |
| `RANGE_PROOF_STRATEGY` | Default: `reserved`. Set to `hosted` to use hosted proof strategy. |
| `AGG_PROOF_STRATEGY` | Default: `reserved`. Set to `hosted` to use hosted proof strategy. |
| `AGG_PROOF_MODE` | Default: `plonk`. Use `groth16` for Groth16 proofs. Builds with `agglayer` also accept `compressed` for proofs consumed by another proof. For on-chain proof modes, update the verifier gateway address in the L2OutputOracle deployment as needed. See [SP1 Contract Addresses](https://docs.succinct.xyz/docs/sp1/verification/contract-addresses) for verifier addresses. |
| `SUBMISSION_INTERVAL` | Default: `1800`. The number of L2 blocks that must be proven before a proof is submitted to the L1. Note: The interval used by the validity service is always >= to the `submissionInterval` configured on the L2OO contract. To allow for the validity service to configure this parameter entirely, set the `submissionInterval` in the contract to `1`. |
| `RANGE_PROOF_INTERVAL` | Default: `1800`. The number of blocks to include in each range proof. For chains with high throughput, you need to decrease this value. |
| `RPC_BATCH_SIZE` | Default: `10`. Number of blocks whose `eth_getBlockByNumber` and `eth_getBlockReceipts` calls are sent together in each JSON-RPC batch. Set lower for RPC providers with smaller batch limits. Values must be greater than zero; invalid values use the default. |
| `RPC_CONCURRENCY` | Default: `10`. Maximum number of concurrent RPC operations used by each fetch path, including block batches, range creation, L1 header fetches, and safe-head lookups. Set lower if your RPC provider rate-limits requests. Values must be greater than zero; invalid values use the default. |
| `RANGE_PROOF_EVM_GAS_LIMIT` | Default: `0`. The total amount of ethereum gas allowed to be in each range proof. If 0, uses the `RANGE_PROOF_INTERVAL` instead to do a fixed number of blocks interval. NOTE: if both `RANGE_PROOF_INTERVAL` and `RANGE_PROOF_EVM_GAS_LIMIT` are set, the number of blocks to include in each range proof is determined either when the cumulative gas reaches `RANGE_PROOF_EVM_GAS_LIMIT` or the number of blocks reaches `RANGE_PROOF_INTERVAL`, whichever occurs first. |
| `MAX_CONCURRENT_PROOF_REQUESTS` | Default: `1`. The maximum number of concurrent proof requests (in mock and real mode). |
| `MAX_CONCURRENT_WITNESS_GEN` | Default: `1`. The maximum number of concurrent witness generation requests. |
| `OP_SUCCINCT_MOCK` | Default: `false`. Set to `true` to run in mock proof mode. The `OPSuccinctL2OutputOracle` contract must be configured to use an `SP1MockVerifier`. |
| `METRICS_PORT` | Default: `8080`. The port to run the metrics server on. |
| `LOOP_INTERVAL` | Default: `60`. The interval (in seconds) between each iteration of the OP Succinct service. |
| `SIGNER_URL` | URL for the Web3Signer. Note: This takes precedence over the `PRIVATE_KEY` environment variable. |
| `SIGNER_ADDRESS` | Address of the account that will be posting output roots to L1. Note: Only set this if the signer is a Web3Signer. Note: Required if `SIGNER_URL` is set. |
| `SAFE_DB_FALLBACK` | Default: `false`. Whether to fallback to timestamp-based L1 head estimation even though SafeDB is not activated for op-node.  When `false`, proposer will panic if SafeDB is not available. It is by default `false` since using the fallback mechanism will result in higher proving cost. |
| `L1_BLOCK_TAG` | Default: `finalized`. Which L1 block to anchor proof generation against. One of `finalized` (Casper FFG finalized, ~13 min), `safe` (FFG justified checkpoint, ~6.4 min), `latest` (chain tip). Non-default values trade cryptoeconomic finality for latency and must only be used by operators who understand the L1-reorg implications for validity-mode chains. See the [L1 block selection](#l1-block-selection) section below. |
| `L1_CONFIRMATIONS` | Default: `0`. Number of additional L1 block confirmations to wait behind the block returned by `L1_BLOCK_TAG` (e.g. `L1_BLOCK_TAG=latest` with `L1_CONFIRMATIONS=4` proves against `latest - 4`). Saturates at 0 if the offset would underflow. |
| `L1_HEAD_BUFFER` | Extra L1 blocks to include when choosing a range proof's L1 head, capped by `L1_BLOCK_TAG` and `L1_CONFIRMATIONS`. When unset, SafeDB adds zero blocks and the timestamp fallback adds 20. An explicit value, including `0`, applies to both. [External aggregation](#externally-driven-aggregation) uses the same value for its SafeDB lookback (default `0`). |
| `OP_SUCCINCT_CONFIG_NAME` | Default: `"opsuccinct_genesis"`. The name of the configuration the proposer will interact with on chain. |
| `OTLP_ENABLED` | Default: `false`. Whether to export logs to [OTLP](https://opentelemetry.io/docs/specs/otel/protocol/). |
| `LOGGER_NAME` | Default: `op-succinct`. This will be the `service.name` exported in the OTLP logs. |
| `OTLP_ENDPOINT` | Default: `http://localhost:4317`. The endpoint to forward OTLP logs to. |
| `USE_KMS_REQUESTER` | Default: ``.  Whether to expect NETWORK_PRIVATE_KEY to be an AWS KMS key ARN instead of a plaintext private key. |
| `MAX_PRICE_PER_PGU` | Default: `300,000,000`. The maximum price per pgu for proving. |
| `PROVING_TIMEOUT` | Default: `14400` (4 hours). The timeout to use for proving (in seconds). |
| `NETWORK_CALLS_TIMEOUT` | Default: `15` (15 seconds). The timeout for network prover calls (in seconds). |
| `RANGE_CYCLE_LIMIT` | Default: `1,000,000,000,000`. The cycle limit to use for range proofs. |
| `RANGE_GAS_LIMIT` | Default: `1,000,000,000,000`. The gas limit to use for range proofs. |
| `AGG_CYCLE_LIMIT` | Default: `1,000,000,000,000`. The cycle limit to use for aggregation proofs. |
| `AGG_GAS_LIMIT` | Default: `1,000,000,000,000`. The gas limit to use for aggregation proofs. |
| `WHITELIST` | Default: ``. The list of prover addresses that are allowed to bid on proof requests. |
| `PRIVATE_STDIN` | Default: `false`. Gated Succinct Prover Network feature. Keeps program inputs private from bidders; [contact us](https://partner.succinct.xyz/) to enable it for your requester account. |
| `MIN_AUCTION_PERIOD` | Default: `1`. The minimum auction period (in seconds). |
| `AUCTION_TIMEOUT` | Default: `60` (1 minute). How long to wait before canceling a proof request that hasn't been assigned (in seconds). |
| `TX_CONFIRMATION_TIMEOUT` | Default: `60`. Maximum time (in seconds) to wait for an L1 transaction to reach the required number of confirmations. Raise on congested L1s to avoid timeout-triggered retries. |
| `GRPC_ADDRESS` | Required in builds with the `agglayer` feature, ignored by all others. Address the aggregation gRPC server listens on (e.g. `[::1]:50051`). See [Externally driven aggregation](#externally-driven-aggregation). |

## Externally driven aggregation

By default the proposer runs the whole validity pipeline: it produces range proofs, aggregates them on a schedule, and submits the aggregation proof to L1.

Builds with the optional `agglayer` cargo feature can instead let an external coordinator decide *when* to aggregate. When `GRPC_ADDRESS` is set, the proposer serves the `proofs.Proofs` service defined in `validity/proto/proofs.proto`.

The proposer still validates the range, generates the witness, and requests the proof from the prover network.
It does this when the coordinator calls `RequestAggProof`, not on the loop's schedule.
The proposer limits the requested L2 end to the safe head at the checkpoint minus the configured L1 lookback. It returns the consecutive completed ranges after the last proven block. It stops at the first gap, or before a range whose recorded L1 head exceeds the checkpoint or is still unknown. This also applies to ranges created with an older buffer. If the first range is ineligible, the coordinator receives `NOT_FOUND` and can retry when a later checkpoint covers the range or its metadata is available.
In real mode, the response contains the prover network request ID and the actual block range.
In mock mode, the response contains the database row ID that the coordinator can pass to `GetMockProof`.
The loop stops queueing and submitting aggregation proofs, but range proof production continues.

External aggregation shares `MAX_CONCURRENT_WITNESS_GEN` and `MAX_CONCURRENT_PROOF_REQUESTS` with scheduled range proofs.
Active requests consume proof capacity until their status is `Complete`, `Failed`, `Cancelled`, or `Invalidated`.
When capacity is full, `RequestAggProof` returns `RESOURCE_EXHAUSTED`; the coordinator must retry later.
Accepted work continues if the coordinator disconnects, and the proposer tracks it through the existing request lifecycle.
The proposer does not apply `AUCTION_TIMEOUT` to external aggregation requests.
The external API supports network and mock proving; startup rejects `SP1_PROVER=cluster`, which cannot return network request IDs.

Enabling the feature switches the proposer into this mode, so `GRPC_ADDRESS` is required and startup fails without it. Default builds are unaffected and ignore the variable. Because a proposer in this mode never submits transactions itself, it only needs an address to attribute proof requests to — `SIGNER_URL` plus `SIGNER_ADDRESS` is sufficient, and the signer endpoint is never contacted.

Prebuilt images are published as `op-succinct-agglayer` and `op-succinct-agglayer-altda` from `validity/Dockerfile.agglayer`.
The AltDA image sets `VALIDITY_FEATURES=agglayer,altda` at build time.
Both images default `GRPC_ADDRESS` to `[::1]:50051`.
Set `[::]:50051` to accept connections from outside the pod.
The gRPC server does not provide authentication or Transport Layer Security.
Expose it only through a trusted private network or a protected proxy.
Building this feature from source requires `protoc`.

## Build the Proposer Service

Build the OP Succinct validity service.

```bash
docker compose build
```

## Run the Proposer

Run the OP Succinct validity service.

```bash
docker compose up
```

To see the logs of the OP Succinct services, run:

```bash
docker compose logs -f
```

After several minutes, the validity service will start to generate range proofs. Once enough range proofs have been generated, an aggregation proof will be created. Once the aggregation proof is complete, it will be submitted to the L1.

To stop the OP Succinct validity service, run:

```bash
docker compose stop
```

## L1 block selection

The proposer decides which L1 block to anchor each proof against using the `L1_BLOCK_TAG` and `L1_CONFIRMATIONS` environment variables. The default (`finalized`, `0`) preserves historical behavior.

| `L1_BLOCK_TAG` | Lag from tip | Security | Reorg handling |
|---|---|---|---|
| `finalized` (default) | ~12.8 min (2 epochs) | Cryptoeconomic (Casper FFG) | Not possible to reorg under the 1/3+ slashing assumption. |
| `safe` | ~6.4 min (1 epoch) | Cryptoeconomic (2/3 validator attestations) | Justified checkpoints have never been reorged on Ethereum mainnet; reverting requires 1/3+ adversarial stake. |
| `latest` | 0s (+ `L1_CONFIRMATIONS`) | Probabilistic, depth-based | Reorgs at small depths are rare post-merge but not cryptoeconomically bounded. |

`L1_CONFIRMATIONS` subtracts additional blocks from the selected tag (e.g. `L1_BLOCK_TAG=latest` with `L1_CONFIRMATIONS=4` resolves to `latest.number - 4`).

### SafeDB requirement for non-default selections (Ethereum / EigenDA)

For Ethereum and EigenDA backends, any non-default selection (tag != `finalized` or `confirmations != 0`) resolves the max provable L2 block via `optimism_safeHeadAtL1Block(resolved_l1_number)`. This RPC requires SafeDB to be activated on the op-node. The proposer hard-fails at startup if SafeDB is unavailable under a non-default selection on these backends. `SAFE_DB_FALLBACK` only applies to the default selection; it does not provide a fallback for the non-default L1 -> L2 resolution path.

### Operational notes

- The existing `succinct_l2_finalized_block` gauge reports the L2 block returned by `eth_getBlockByNumber("finalized")`, regardless of `L1_BLOCK_TAG`.
  A separate `succinct_l2_max_provable_block` gauge reports the L2 block the host is actually willing to anchor a proof against under the current backend + L1 selection (matches `succinct_l2_finalized_block` under default Ethereum/EigenDA; reflects the L2 safe head at the configured L1 anchor under non-default Ethereum/EigenDA).
- The proposer reports invalid L1 settings at startup. Scripts that use the infallible `OPSuccinctDataFetcher::new()` constructor panic on invalid settings.
