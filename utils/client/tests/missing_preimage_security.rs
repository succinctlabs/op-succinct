use std::sync::Arc;

use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::{keccak256, FixedBytes, B256};
use alloy_rlp::Encodable;
use kona_derive::{
    AttributesProvider, BatchQueue, BatchStream, BatchStreamProvider, NextBatchProvider,
    OriginAdvancer, OriginProvider, PipelineError, PipelineResult, Stage,
};
use kona_genesis::{RollupConfig, SystemConfig};
use kona_preimage::{errors::PreimageOracleError, PreimageKey, PreimageOracleClient};
use kona_proof::l2::OracleL2ChainProvider;
use kona_protocol::{Batch, BatchValidity, BlockInfo, L2BlockInfo, SpanBatch, SpanBatchElement};
use op_succinct_client_utils::witness::{
    preimage_store::PreimageStore, BlobData, DefaultWitnessData, WitnessData,
};

struct Fixture {
    witness: PreimageStore,
    config: RollupConfig,
    l1_origin: BlockInfo,
    safe_head: L2BlockInfo,
    batch: SpanBatch,
    parent_hash: B256,
}

fn save_header(store: &mut PreimageStore, header: &Header) -> B256 {
    let hash = header.hash_slow();
    let mut encoded = Vec::new();
    header.encode(&mut encoded);
    store.save_preimage(PreimageKey::new_keccak256(*hash), encoded).unwrap();
    hash
}

fn make_fixture(withhold_parent_header: bool) -> Fixture {
    let l1_origin = BlockInfo::new(B256::repeat_byte(0x11), 1, B256::ZERO, 100);
    let mut witness = PreimageStore::default();

    let empty_root = keccak256([0x80]);
    witness.save_preimage(PreimageKey::new_keccak256(*empty_root), vec![0x80]).unwrap();

    let parent =
        Header { number: 0, timestamp: 100, transactions_root: empty_root, ..Default::default() };

    let parent_hash = if withhold_parent_header {
        parent.hash_slow()
    } else {
        save_header(&mut witness, &parent)
    };

    let safe_head_hash = save_header(
        &mut witness,
        &Header {
            number: 1,
            timestamp: 101,
            parent_hash,
            transactions_root: empty_root,
            ..Default::default()
        },
    );

    let mut config = RollupConfig { block_time: 1, ..Default::default() };
    config.hardforks.delta_time = Some(0);
    config.hardforks.holocene_time = Some(0);
    config.genesis.l1 = BlockNumHash { number: 1, hash: l1_origin.hash };
    config.genesis.l2 = BlockNumHash { number: 0, hash: parent_hash };
    config.genesis.l2_time = 100;

    let safe_head = L2BlockInfo {
        block_info: BlockInfo::new(safe_head_hash, 1, parent_hash, 101),
        l1_origin: BlockNumHash { number: 1, hash: l1_origin.hash },
        seq_num: 1,
    };

    let batch = SpanBatch {
        parent_check: FixedBytes::from_slice(&parent_hash[..20]),
        l1_origin_check: FixedBytes::from_slice(&l1_origin.hash[..20]),
        batches: vec![
            SpanBatchElement { epoch_num: 1, timestamp: 101, transactions: vec![] },
            SpanBatchElement { epoch_num: 1, timestamp: 102, transactions: vec![] },
        ],
        ..Default::default()
    };

    Fixture { witness, config, l1_origin, safe_head, batch, parent_hash }
}

async fn check_prefix(fixture: Fixture) -> (BatchValidity, Option<L2BlockInfo>, B256) {
    let (oracle, _) = DefaultWitnessData::from_parts(fixture.witness, BlobData::default())
        .get_oracle_and_blob_provider()
        .await
        .unwrap();

    let mut provider = OracleL2ChainProvider::new(
        fixture.safe_head.block_info.hash,
        Arc::new(fixture.config.clone()),
        oracle,
    );

    let result = fixture
        .batch
        .check_batch_prefix(
            &fixture.config,
            &[fixture.l1_origin],
            fixture.safe_head,
            &fixture.l1_origin,
            &mut provider,
        )
        .await;

    (result.0, result.1, fixture.parent_hash)
}

#[tokio::test(flavor = "multi_thread")]
async fn complete_witness_accepts_overlapping_span_batch() {
    let (validity, parent, parent_hash) = check_prefix(make_fixture(false)).await;

    assert_eq!(validity, BatchValidity::Accept);
    assert_eq!(parent.map(|info| info.block_info.hash), Some(parent_hash));
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "requested preimage key not present in witness")]
async fn missing_parent_header_aborts_span_prefix_validation() {
    let _ = check_prefix(make_fixture(true)).await;
}

async fn check_holocene(fixture: Fixture) -> BatchValidity {
    let Fixture { witness, config, l1_origin, safe_head, batch, .. } = fixture;

    let (oracle, _) = DefaultWitnessData::from_parts(witness, BlobData::default())
        .get_oracle_and_blob_provider()
        .await
        .unwrap();

    let mut provider =
        OracleL2ChainProvider::new(safe_head.block_info.hash, Arc::new(config.clone()), oracle);

    batch.check_batch_holocene(&config, &[l1_origin], safe_head, &l1_origin, &mut provider).await
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "requested preimage key not present in witness")]
async fn holocene_validation_aborts_when_parent_header_is_missing() {
    let _ = check_holocene(make_fixture(true)).await;
}

#[derive(Debug)]
struct OneSpanBatchSource {
    origin: BlockInfo,
    batches: Vec<Batch>,
}

impl OriginProvider for OneSpanBatchSource {
    fn origin(&self) -> Option<BlockInfo> {
        Some(self.origin)
    }
}

#[async_trait::async_trait]
impl BatchStreamProvider for OneSpanBatchSource {
    fn flush(&mut self) {
        self.batches.clear();
    }

    async fn next_batch(&mut self) -> PipelineResult<Batch> {
        self.batches.pop().ok_or(PipelineError::Eof.temp())
    }
}

#[async_trait::async_trait]
impl OriginAdvancer for OneSpanBatchSource {
    async fn advance_origin(&mut self) -> PipelineResult<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl Stage for OneSpanBatchSource {
    async fn reset(&mut self, _: BlockNumHash, _: SystemConfig) -> PipelineResult<()> {
        Ok(())
    }

    async fn activate(&mut self) -> PipelineResult<()> {
        Ok(())
    }

    async fn flush_channel(&mut self) -> PipelineResult<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "requested preimage key not present in witness")]
async fn batch_stream_aborts_when_parent_header_is_missing() {
    let fixture = make_fixture(true);

    let (oracle, _) = DefaultWitnessData::from_parts(fixture.witness, BlobData::default())
        .get_oracle_and_blob_provider()
        .await
        .unwrap();

    let provider = OracleL2ChainProvider::new(
        fixture.safe_head.block_info.hash,
        Arc::new(fixture.config.clone()),
        oracle,
    );

    let source =
        OneSpanBatchSource { origin: fixture.l1_origin, batches: vec![Batch::Span(fixture.batch)] };

    let mut stream = BatchStream::new(source, Arc::new(fixture.config), provider);

    let _ = stream.next_batch(fixture.safe_head, &[fixture.l1_origin]).await;
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "requested preimage key not present in witness")]
async fn batch_queue_aborts_before_empty_batch_fallback() {
    let mut fixture = make_fixture(true);
    fixture.config.seq_window_size = 1;

    let (oracle, _) = DefaultWitnessData::from_parts(fixture.witness, BlobData::default())
        .get_oracle_and_blob_provider()
        .await
        .unwrap();

    let provider = OracleL2ChainProvider::new(
        fixture.safe_head.block_info.hash,
        Arc::new(fixture.config.clone()),
        oracle,
    );

    let epoch = BlockInfo::new(B256::repeat_byte(0x22), 2, B256::ZERO, 102);
    let next_origin = BlockInfo::new(B256::repeat_byte(0x33), 3, B256::ZERO, 104);

    let source =
        OneSpanBatchSource { origin: next_origin, batches: vec![Batch::Span(fixture.batch)] };

    let config = Arc::new(fixture.config.clone());
    let stream = BatchStream::new(source, config.clone(), provider.clone());
    let mut queue = BatchQueue::new(config, stream, provider);

    queue.origin = Some(next_origin);
    queue.l1_blocks = vec![epoch, next_origin];

    let _ = queue.next_batch(fixture.safe_head).await;
}

#[tokio::test]
async fn host_preimage_store_keeps_missing_key_recoverable() {
    let key = PreimageKey::new_keccak256(*keccak256([0x01]));
    let store = PreimageStore::default();
    let error = store.get(key).await.unwrap_err();

    assert!(matches!(error, PreimageOracleError::InvalidPreimageKey));
}
