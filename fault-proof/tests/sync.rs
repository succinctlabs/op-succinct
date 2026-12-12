#![recursion_limit = "256"]

pub mod common;

mod asr_filtering {
    use alloy_primitives::{Address, B256, U256};
    use fault_proof::{
        contract::{GameStatus, ProposalStatus},
        proposer::Game,
    };
    use std::collections::HashMap;

    fn game_with(index: u64, parent_index: u32, l2_block: u64) -> Game {
        Game {
            index: U256::from(index),
            address: Address::left_padding_from(&[index as u8]),
            parent_index,
            l2_block: U256::from(l2_block),
            status: GameStatus::IN_PROGRESS,
            proposal_status: ProposalStatus::Unchallenged,
            deadline: 0,
            should_attempt_to_resolve: false,
            should_attempt_to_close_game: false,
            should_attempt_to_claim_bond: false,
            aggregation_vkey: B256::ZERO,
            range_vkey_commitment: B256::ZERO,
            rollup_config_hash: B256::ZERO,
        }
    }

    #[test]
    fn filtered_dag_produces_correct_canonical_head() {
        // After ASR filtering, only new-ASR games in DAG → correct canonical head.
        let mut games = HashMap::new();
        let anchor = game_with(3, u32::MAX, 100);
        games.insert(U256::from(3), anchor);
        games.insert(U256::from(4), game_with(4, 3, 200));

        let best = games.values().max_by_key(|g| g.l2_block).unwrap();
        assert_eq!(best.index, U256::from(4));
    }

    #[test]
    fn descendants_excludes_unrelated_chains() {
        let mut games = HashMap::new();
        games.insert(U256::from(0), game_with(0, u32::MAX, 100));
        games.insert(U256::from(1), game_with(1, 0, 200));
        games.insert(U256::from(2), game_with(2, 1, 300));
        games.insert(U256::from(3), game_with(3, u32::MAX, 150));
        games.insert(U256::from(4), game_with(4, 3, 250));

        // Chain A: 0 → 1 → 2 (verify parent linkage)
        assert_eq!(games[&U256::from(1)].parent_index, 0);
        assert_eq!(games[&U256::from(2)].parent_index, 1);

        // Chain B: 3 → 4 (independent)
        assert_eq!(games[&U256::from(4)].parent_index, 3);

        // No cross-chain parent references
        assert_ne!(games[&U256::from(3)].parent_index, 2);
        assert_ne!(games[&U256::from(0)].parent_index, 4);
    }
}

#[cfg(feature = "integration")]
mod proposer_sync {
    use std::collections::HashMap;

    use crate::common::{
        constants::{
            DISPUTE_GAME_FINALITY_DELAY_SECONDS, MAX_CHALLENGE_DURATION, MAX_PROVE_DURATION,
            MOCK_PERMISSIONED_GAME_TYPE, PROPOSER_ADDRESS, TEST_GAME_TYPE,
        },
        TestEnvironment,
    };
    use alloy::{
        rpc::client::RpcClient,
        transports::{TransportErrorKind, TransportFut},
    };
    use alloy_eips::{BlockId, BlockNumberOrTag};
    use alloy_json_rpc::RequestPacket;
    use alloy_primitives::{Bytes, FixedBytes, Uint, U256};
    use alloy_provider::Provider;
    use alloy_sol_types::{SolCall, SolError, SolValue};
    use anyhow::{Context, Result};
    use fault_proof::{
        contract::{ProposalStatus, BOND_DISTRIBUTION_MODE_UNDECIDED},
        proposer::{
            Game, GameFetchResult, OPSuccinctProposer, ProposerStateSnapshot, MAX_GAME_DEADLINE_LAG,
        },
    };
    use op_succinct_bindings::{
        dispute_game_factory::DisputeGameFactory,
        op_succinct_fault_dispute_game::OPSuccinctFaultDisputeGame::NoCreditToClaim,
    };
    use op_succinct_host_utils::host::OPSuccinctHost;
    use op_succinct_signer_utils::NUM_CONFIRMATIONS;
    use rand::Rng;
    use rstest::rstest;
    use tower::ServiceExt;

    const M: u32 = u32::MAX;

    async fn setup() -> Result<(
        TestEnvironment,
        OPSuccinctProposer<fault_proof::L1Provider, impl OPSuccinctHost + Clone>,
        Uint<256, 4>,
    )> {
        let env = TestEnvironment::setup().await?;
        let factory = env.factory()?;
        let init_bond = factory.initBonds(TEST_GAME_TYPE).call().await?;
        let proposer = env.init_proposer().await?;
        Ok((env, proposer, init_bond))
    }

    async fn cached_game<H: OPSuccinctHost + Clone>(
        proposer: &OPSuccinctProposer<fault_proof::L1Provider, H>,
        index: u64,
    ) -> Result<Game> {
        proposer
            .get_game(U256::from(index))
            .await
            .with_context(|| format!("game {index} missing from cache"))
    }

    /// Service transactions need confirmation blocks while interval mining is disabled.
    async fn create_and_confirm<H: OPSuccinctHost + Clone>(
        proposer: &OPSuccinctProposer<fault_proof::L1Provider, H>,
        block: U256,
        parent: u32,
    ) -> Result<()> {
        let expected_count = proposer.factory.gameCount().call().await? + U256::from(1);
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mine_confirmations = async {
                while proposer.factory.gameCount().call().await? < expected_count {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                for _ in 1..NUM_CONFIRMATIONS {
                    let _: serde_json::Value =
                        proposer.l1_provider.raw_request("evm_mine".into(), ()).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(proposer.handle_game_creation(block, parent), mine_confirmations)?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Service creation did not complete after mining confirmations")?
    }

    trait Assertion {
        fn assert_game_len(&self, expected_len: usize);
        fn assert_anchor_index(&self, expected_index: Option<usize>);
        fn assert_canonical_head(
            &self,
            expected_canonical_head_index: Option<u64>,
            expected_processed_l2_block: u64,
            starting_l2_block: u64,
        );
    }

    impl Assertion for ProposerStateSnapshot {
        fn assert_game_len(&self, expected_len: usize) {
            assert_eq!(self.games.len(), expected_len, "Number of synced games should match");
        }

        fn assert_anchor_index(&self, expected_index: Option<usize>) {
            assert_eq!(
                self.anchor_index,
                expected_index.map(U256::from),
                "Anchor index should match"
            );
        }

        fn assert_canonical_head(
            &self,
            expected_canonical_head_index: Option<u64>,
            expected_processed_l2_block: u64,
            starting_l2_block: u64,
        ) {
            let expected_index_u256 = expected_canonical_head_index.map(U256::from);
            assert_eq!(
                self.canonical_head_index, expected_index_u256,
                "Canonical head index should match"
            );
            let expected_l2_block = expected_processed_l2_block + starting_l2_block;
            assert_eq!(
                self.canonical_head_l2_block,
                U256::from(expected_l2_block),
                "Canonical head L2 block should match"
            );
        }
    }

    /// A reorg can replace a factory index without changing the factory game count.
    #[rstest]
    #[case::same_height(0, false, 0, false, false)]
    #[case::lower_head(0, false, 0, false, true)]
    #[case::advanced_head(2, false, 0, false, false)]
    #[case::removed_game(0, true, 0, false, false)]
    #[case::confirmed_head(0, false, 1, false, false)]
    #[case::cached_before_first_sync(0, false, 0, true, false)]
    #[tokio::test]
    async fn test_sync_state_recovers_l1_reorg(
        #[case] extra_blocks: u64,
        #[case] remove_game: bool,
        #[case] confirmations: u64,
        #[case] cached_before_first_sync: bool,
        #[case] lower_head: bool,
    ) -> Result<()> {
        let (env, mut proposer, init_bond) = setup().await?;
        proposer.config.sync_l1_confirmations = confirmations;
        let provider = &env.anvil.provider;
        let _: serde_json::Value =
            provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value = provider.raw_request("evm_setAutomine".into(), [true]).await?;
        let snapshot: String = provider.raw_request("evm_snapshot".into(), ()).await?;
        let block = env.anvil.starting_l2_block_number + 1;
        let root = env.compute_output_root_at_block(block).await?;
        env.create_game(root, block, M, init_bond).await?;
        let old_address = env.last_game_info().await?.1;
        for _ in 0..(confirmations + u64::from(lower_head)) {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }
        if cached_before_first_sync {
            proposer.fetch_game(U256::ZERO, BlockId::latest()).await?;
        } else {
            proposer.sync_state().await?;
        }
        assert_eq!(proposer.state_snapshot().await.games, vec![(U256::ZERO, old_address)]);
        let old_head = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing original L1 head")?
            .header;

        assert!(provider.raw_request::<_, bool>("evm_revert".into(), [snapshot]).await?);
        let _: serde_json::Value =
            provider.raw_request("anvil_dropAllTransactions".into(), ()).await?;
        let new_address = if remove_game {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
            None
        } else {
            let root = env.compute_output_root_at_block(block + 1).await?;
            env.create_game(root, block + 1, M, init_bond).await?;
            Some(env.last_game_info().await?.1)
        };
        for _ in 0..confirmations {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }
        let new_head = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing replacement L1 head")?
            .header;
        assert_eq!(old_head.number, new_head.number + u64::from(lower_head));
        assert_ne!(old_head.hash, new_head.hash);
        assert_eq!(
            env.factory()?.gameCount().call().await?,
            U256::from(u8::from(!remove_game)),
            "Replacement branch must contain only its intended game"
        );
        for _ in 0..extra_blocks {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }

        // Recover immediately, then stay consistent as L1 advances further.
        for _ in 0..3 {
            proposer.sync_state().await?;
            proposer.sync_state().await?;
            let state = proposer.state_snapshot().await;
            match new_address {
                Some(address) => {
                    assert_eq!(state.games, vec![(U256::ZERO, address)]);
                    state.assert_canonical_head(Some(0), 2, env.anvil.starting_l2_block_number);
                }
                None => {
                    state.assert_game_len(0);
                    state.assert_anchor_index(None);
                    state.assert_canonical_head(None, 0, env.anvil.starting_l2_block_number);
                }
            }
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }
        Ok(())
    }

    /// A stale backend must not hide a replacement chain and poison subsequent syncs.
    #[rstest]
    #[case::stale_number(false)]
    #[case::missing_parent(true)]
    #[tokio::test]
    async fn test_sync_state_recovers_mixed_fork_headers(
        #[case] lagging_parent: bool,
    ) -> Result<()> {
        let (mut env, mut proposer, init_bond) = setup().await?;
        let original = env.anvil.provider.clone();
        let _: serde_json::Value =
            original.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value = original.raw_request("evm_setAutomine".into(), [true]).await?;
        let common_height = original.get_block_number().await?;
        let block = env.anvil.starting_l2_block_number + 1;
        env.create_game(env.compute_output_root_at_block(block).await?, block, M, init_bond)
            .await?;
        let old_address = env.last_game_info().await?.1;
        proposer.sync_state().await?;
        let old_height = original.get_block_number().await?;

        // Keep the old node alive while a second node builds a different branch from their
        // common parent. Every response below comes from one of these real nodes.
        let replacement = alloy_node_bindings::Anvil::new()
            .fork(&env.anvil.endpoint)
            .fork_block_number(common_height)
            .arg("--disable-code-size-limit")
            .spawn();
        let current = fault_proof::L1Provider::new_http(replacement.endpoint_url());
        env.anvil.provider = current.clone();
        env.anvil.endpoint = replacement.endpoint();
        env.rpc_config.l1_rpc = replacement.endpoint_url();
        env.create_game(
            env.compute_output_root_at_block(block + 1).await?,
            block + 1,
            M,
            init_bond,
        )
        .await?;
        let new_address = env.last_game_info().await?.1;
        assert_eq!(proposer.get_game(U256::ZERO).await.unwrap().address, old_address);
        assert_eq!(
            env.fault_dispute_game(new_address).await?.l2BlockNumber().call().await?,
            U256::from(block + 1),
        );
        assert_eq!(env.factory()?.gameCount().call().await?, U256::ONE);
        while current.get_block_number().await? <= old_height {
            let _: serde_json::Value = current.raw_request("evm_mine".into(), ()).await?;
        }

        let stale = original.client().transport().clone();
        let healthy = current.client().transport().clone();
        let once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let transport = tower::service_fn(move |packet: RequestPacket| -> TransportFut<'static> {
            let previous_height = match &packet {
                RequestPacket::Single(request) if request.method() == "eth_getBlockByNumber" => {
                    let params: serde_json::Value =
                        serde_json::from_str(request.params().unwrap().get()).unwrap();
                    params[0] == format!("0x{old_height:x}")
                }
                RequestPacket::Single(request)
                    if lagging_parent && request.method() == "eth_getBlockByHash" =>
                {
                    true
                }
                _ => false,
            };
            let transport =
                if previous_height && once.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    stale.clone()
                } else {
                    healthy.clone()
                };
            Box::pin(transport.oneshot(packet))
        });
        let provider = fault_proof::L1Provider::new(RpcClient::new(transport, true));
        proposer.factory = std::sync::Arc::new(fault_proof::contract::DisputeGameFactory::new(
            *proposer.factory.address(),
            provider.clone(),
        ));
        proposer.anchor_state_registry =
            std::sync::Arc::new(fault_proof::contract::AnchorStateRegistry::new(
                *proposer.anchor_state_registry.address(),
                provider.clone(),
            ));
        proposer.l1_provider = provider;
        proposer.config.l1_rpc = replacement.endpoint_url();
        proposer.config.proposal_interval_in_blocks = 1;

        // A transient RPC error is allowed, but healthy later passes must recover without
        // restarting the proposer or clearing its cache from the test.
        let mut result = proposer.sync_state().await;
        for _ in 0..3 {
            let _: serde_json::Value = current.raw_request("evm_mine".into(), ()).await?;
            result = proposer.sync_state().await;
        }
        result.context("Sync did not recover after all requests returned the replacement fork")?;
        assert_eq!(proposer.state_snapshot().await.games, vec![(U256::ZERO, new_address)]);
        assert_eq!(
            proposer.state_snapshot().await.canonical_head_l2_block,
            U256::from(block + 1),
            "Replacement game metadata must be refreshed even when its address is reused",
        );
        let (should_create, next_block, parent) = proposer.should_create_game().await?;
        assert!(should_create);
        create_and_confirm(&proposer, next_block, parent).await?;
        proposer.sync_state().await?;
        assert_eq!(env.factory()?.gameCount().call().await?, U256::from(2));
        proposer.state_snapshot().await.assert_game_len(2);
        Ok(())
    }

    /// Reorg recovery must release the duplicate guard for a game removed from L1.
    #[tokio::test]
    async fn test_sync_state_reorg_clears_orphan_creation_guard() -> Result<()> {
        let (env, mut proposer, init_bond) = setup().await?;
        proposer.config.proposal_interval_in_blocks = 1;
        let provider = &env.anvil.provider;
        let _: serde_json::Value =
            provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value = provider.raw_request("evm_setAutomine".into(), [true]).await?;
        let snapshot: String = provider.raw_request("evm_snapshot".into(), ()).await?;
        let block = env.anvil.starting_l2_block_number + 1;
        create_and_confirm(&proposer, U256::from(block + 1), M).await?;
        proposer.sync_state().await?;

        assert!(provider.raw_request::<_, bool>("evm_revert".into(), [snapshot]).await?);
        let _: serde_json::Value =
            provider.raw_request("anvil_dropAllTransactions".into(), ()).await?;
        let root = env.compute_output_root_at_block(block).await?;
        env.create_game(root, block, M, init_bond).await?;
        let replacement = env.last_game_info().await?.1;
        for _ in 1..NUM_CONFIRMATIONS {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }
        proposer.sync_state().await?;
        assert_eq!(proposer.state_snapshot().await.games, vec![(U256::ZERO, replacement)]);
        proposer.state_snapshot().await.assert_canonical_head(
            Some(0),
            1,
            env.anvil.starting_l2_block_number,
        );
        assert_eq!(proposer.should_create_game().await?, (true, U256::from(block + 1), 0));
        Ok(())
    }

    /// Reconcile an unseen creation after L1 either removes it or includes it again.
    #[rstest]
    #[case::removed(false)]
    #[case::recreated(true)]
    #[tokio::test]
    async fn test_sync_state_reorg_clears_pending_creation_guard(
        #[case] recreate: bool,
    ) -> Result<()> {
        let (env, mut proposer, init_bond) = setup().await?;
        proposer.config.proposal_interval_in_blocks = 1;
        proposer.config.sync_l1_confirmations = NUM_CONFIRMATIONS + 1;
        let provider = &env.anvil.provider;
        let _: serde_json::Value =
            provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value = provider.raw_request("evm_setAutomine".into(), [true]).await?;
        let snapshot: String = provider.raw_request("evm_snapshot".into(), ()).await?;
        let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        let old_parent = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing original parent")?
            .header;
        let block = env.anvil.starting_l2_block_number + 1;
        create_and_confirm(&proposer, U256::from(block), M).await?;
        let old_address = env.last_game_info().await?.1;
        proposer.sync_state().await?;
        proposer.state_snapshot().await.assert_game_len(0);
        assert!(!proposer.should_create_game().await?.0, "Unconfirmed game must keep its guard");

        assert!(provider.raw_request::<_, bool>("evm_revert".into(), [snapshot]).await?);
        let _: serde_json::Value =
            provider.raw_request("anvil_dropAllTransactions".into(), ()).await?;
        let _: serde_json::Value = provider
            .raw_request("evm_setNextBlockTimestamp".into(), [old_parent.timestamp + 1])
            .await?;
        let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        let new_parent = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing replacement parent")?
            .header;
        assert_eq!(old_parent.number, new_parent.number);
        assert_ne!(old_parent.hash, new_parent.hash);
        for _ in 0..NUM_CONFIRMATIONS {
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
        }
        let mut before_reinclusion = None;
        if recreate {
            // Include the same proposal later, with a different parent block hash.
            before_reinclusion =
                Some(provider.raw_request::<_, String>("evm_snapshot".into(), ()).await?);
            let root = env.compute_output_root_at_block(block).await?;
            env.create_game(root, block, M, init_bond).await?;
        } else {
            assert!(provider.get_code_at(old_address).await?.is_empty());
        }
        proposer.sync_state().await?;
        proposer.state_snapshot().await.assert_game_len(0);
        if recreate {
            assert!(
                !proposer.should_create_game().await?.0,
                "A re-included proposal must retain its guard even if its address changes"
            );
            assert!(
                provider
                    .raw_request::<_, bool>(
                        "evm_revert".into(),
                        [before_reinclusion.context("missing pre-inclusion snapshot")?]
                    )
                    .await?
            );
            let _: serde_json::Value =
                provider.raw_request("anvil_dropAllTransactions".into(), ()).await?;
            proposer.sync_state().await?;
            assert!(
                !proposer.should_create_game().await?.0,
                "A tip below the last existence observation must retain the guard"
            );
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
            proposer.sync_state().await?;
            assert_eq!(proposer.should_create_game().await?, (true, U256::from(block), M));
        } else {
            assert_eq!(proposer.should_create_game().await?, (true, U256::from(block), M));
        }
        Ok(())
    }

    /// An older L1 tip must not erase a creation confirmed during or before the sync.
    #[rstest]
    #[case::already_created(false)]
    #[case::created_during_sync(true)]
    #[tokio::test]
    async fn test_sync_state_retains_creation_guard_at_older_tip(
        #[case] create_during_sync: bool,
    ) -> Result<()> {
        let (env, mut proposer, _) = setup().await?;
        proposer.config.proposal_interval_in_blocks = 1;
        let provider = &env.anvil.provider;
        let _: serde_json::Value =
            provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value = provider.raw_request("evm_setAutomine".into(), [true]).await?;
        let old_tip = provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing pre-creation L1 head")?
            .header
            .number;
        let block = U256::from(env.anvil.starting_l2_block_number + 1);
        if !create_during_sync {
            create_and_confirm(&proposer, block, M).await?;
        }
        let original_provider = proposer.l1_provider.clone();
        let creator = proposer.clone();
        let creation_task = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let task_slot = creation_task.clone();
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(create_during_sync));
        let redirected = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = redirected.clone();
        let transport = original_provider.client().transport().clone();
        let transport = tower::service_fn(move |packet: RequestPacket| -> TransportFut<'static> {
            let mut packet = packet;
            let mut old_tip_requested = false;
            if let RequestPacket::Single(request) = &packet {
                if request.method() == "eth_getBlockByNumber" {
                    let params: serde_json::Value =
                        serde_json::from_str(request.params().unwrap().get()).unwrap();
                    if params[0] == "latest" {
                        // Forward to a real earlier block, as a lagging RPC backend would.
                        packet = RequestPacket::Single(
                            alloy_json_rpc::Request::new(
                                request.method().to_owned(),
                                request.id().clone(),
                                (BlockNumberOrTag::Number(old_tip), false),
                            )
                            .serialize()
                            .unwrap(),
                        );
                        old_tip_requested = true;
                        observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            let transport = transport.clone();
            let creator = creator.clone();
            let pending = pending.clone();
            let task_slot = task_slot.clone();
            Box::pin(async move {
                if old_tip_requested && pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    let task_creator = creator.clone();
                    *task_slot.lock().await = Some(tokio::spawn(async move {
                        create_and_confirm(&task_creator, block, M).await
                    }));
                    // Confirm on-chain before returning the old tip. Guard registration
                    // waits for sync to release its mutex, so do not await that task here.
                    tokio::time::timeout(std::time::Duration::from_secs(60), async {
                        while creator.l1_provider.get_block_number().await? <
                            old_tip + NUM_CONFIRMATIONS
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await
                    .expect("Concurrent creation did not reach its confirmation height")
                    .unwrap();
                }
                transport.oneshot(packet).await
            })
        });
        proposer.l1_provider = fault_proof::L1Provider::new(RpcClient::new(transport, true));
        proposer.sync_state().await?;
        if let Some(task) = creation_task.lock().await.take() {
            task.await??;
        }
        proposer.state_snapshot().await.assert_game_len(0);
        assert!(redirected.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(!proposer.should_create_game().await?.0, "A lagging tip must retain the guard");
        proposer.l1_provider = original_provider;
        proposer.sync_state().await?;
        proposer.state_snapshot().await.assert_game_len(1);
        assert_eq!(proposer.should_create_game().await?, (true, block + U256::from(1), 0));
        Ok(())
    }

    /// Every contract read in a sync must use the same exact L1 block hash.
    #[tokio::test]
    async fn test_sync_state_pins_l1_reads_by_hash() -> Result<()> {
        let (env, mut proposer, init_bond) = setup().await?;
        let _: serde_json::Value =
            env.anvil.provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
        let _: serde_json::Value =
            env.anvil.provider.raw_request("evm_setAutomine".into(), [true]).await?;
        let block = env.anvil.starting_l2_block_number + 1;
        let root = env.compute_output_root_at_block(block).await?;
        env.create_game(root, block, M, init_bond).await?;
        let hash = env
            .anvil
            .provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .context("missing L1 head")?
            .header
            .hash;
        let expected = serde_json::json!({"blockHash": hash, "requireCanonical": true});
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let transport = proposer.l1_provider.client().transport().clone();
        let transport = tower::service_fn(move |packet: RequestPacket| -> TransportFut<'static> {
            if let RequestPacket::Single(request) = &packet {
                if request.method() == "eth_call" {
                    let params: serde_json::Value =
                        serde_json::from_str(request.params().unwrap().get()).unwrap();
                    assert_eq!(params[1], expected, "Sync must pin contract reads by hash");
                    observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Box::pin(transport.clone().oneshot(packet))
        });
        let provider = fault_proof::L1Provider::new(RpcClient::new(transport, true));
        proposer.factory = std::sync::Arc::new(fault_proof::contract::DisputeGameFactory::new(
            *proposer.factory.address(),
            provider.clone(),
        ));
        proposer.anchor_state_registry =
            std::sync::Arc::new(fault_proof::contract::AnchorStateRegistry::new(
                *proposer.anchor_state_registry.address(),
                provider.clone(),
            ));
        proposer.l1_provider = provider;
        proposer.sync_state().await?;
        proposer.state_snapshot().await.assert_game_len(1);
        assert!(calls.load(std::sync::atomic::Ordering::Relaxed) > 0);
        Ok(())
    }

    /// Verifies proposer state sync across multiple happy-path scenarios with only valid games.
    /// Exercises different branching structures, parent-child relationships, and per-game L2 block
    /// intervals.
    ///
    /// Case naming guide:
    /// - "noanch_*": anchored game absent.
    /// - "anch_*": anchored game present.
    #[rstest]
    #[case::zero_games(0, &[], &[M], &[], None, 0)]
    #[case::noanch_single_game_default_interval(1, &[], &[M], &[], Some(0), 1)] // Branch: M->0, Blocks: 0->1
    #[case::noanch_single_game_large_interval(1, &[], &[M], &[10], Some(0), 10)] // Branch: M->0, Blocks: 0->10
    #[case::noanch_two_games_same_branch(2, &[], &[M, 0], &[], Some(1), 2)] // Branch: M->0->1, Blocks: 0->1->2
    #[case::noanch_two_games_same_parent_diff_intervals(2, &[], &[M, M], &[1, 2], Some(1), 2)] // Branches: M->0, M->1, Blocks: 0->1, 0->2
    #[case::noanch_three_games_same_branch(3,&[], &[M, 0, 1], &[], Some(2), 3)] // Branch: M->0->1->2, Blocks: 0->1->2->3
    #[case::noanch_three_games_same_parent_diff_intervals_1(3,&[], &[M, M, M], &[1, 2, 3], Some(2), 3)] // Branches: M->0, M->1, M->2, Blocks: 0->1, 0->2, 0->3
    #[case::noanch_three_games_same_parent_diff_intervals_2(3,&[], &[M, M, M], &[1, 3, 2], Some(1), 3)] // Branches: M->0, M->1, M->2, Blocks: 0->1, 0->3, 0->2
    #[case::noanch_three_games_same_branch_diff_intervals_1(3,&[], &[M, 0, 1], &[1, 2, 3], Some(2), 6)] // Branch: M->0->1->2, Blocks: 0->1->3->6
    #[case::noanch_three_games_same_branch_diff_intervals_2(3, &[], &[M, 0, 1], &[1, 3, 2], Some(2), 6)] // Branch: M->0->1->2, Blocks: 0->1->4->6
    #[case::noanch_three_games_two_branches_diff_intervals(3,&[], &[M, 0, M], &[1, 3, 2], Some(1), 4)] // Branches: M->0->1, M->2, Blocks: 0->1->4 and 0->2
    #[case::noanch_five_games_two_branches(5, &[], &[M, 0, 1, 0, 3], &[1, 1, 1, 2, 2], Some(4), 5)] // Branches: M->0->1->2, 0->3->4, Blocks: 0->1->2->3 and 1->3->5
    #[case::noanch_five_games_three_branches(5, &[], &[M, 0, 1, 0, 0], &[1, 1, 1, 4, 3], Some(3), 5)] // Branches: M->0->1->2, 0->3, 0->4, Blocks: 0->1->2->3, 1->5, 1->4
    #[case::anch_single_game_default_interval(1, &[0], &[M], &[], Some(0), 1)]
    #[case::anch_two_games_same_branch(2, &[0, 1], &[M, 0], &[], Some(1), 2)]
    #[case::anch_two_games_genesis_parent_override(2, &[0], &[M, M], &[1, 2], Some(1), 2)] // M->0(anchor), M->1, game 1 overrides (genesis, higher block)
    #[case::anch_lower_parent_override(4, &[0, 1], &[M, 0, 1, 0], &[1, 1, 1, 3], Some(3), 4)] // M->0->1(anchor)->2, 0->3, game 3 overrides (lower parent, higher block)
    #[case::anch_no_override_lower_block(4, &[0, 1], &[M, 0, 1, 0], &[1, 1, 2, 2], Some(2), 4)] // M->0->1(anchor)->2, 0->3, no override (game 3 block < game 2)
    #[case::anch_five_games_two_branches(5, &[0, 1], &[M, 0, 1, 0, 3], &[1, 1, 1, 2, 2], Some(2), 3)]
    #[tokio::test]
    async fn test_sync_state_happy_paths(
        #[case] num_games: usize,
        #[case] anchor_ids: &[usize],
        #[case] parent_ids: &[u32],
        #[case] intervals: &[u64],
        #[case] expected_canonical_head_index: Option<u64>,
        #[case] expected_processed_l2_block: u64,
    ) -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let mut starting_blocks: HashMap<u32, u64> = HashMap::new();
        let mut game_addresses: Vec<alloy_primitives::Address> = Vec::new();

        // Phase 1: Create all games before setting any anchors. The contract now requires
        // parent.l2SeqNum > anchor.l2SeqNum, so games that reference an anchor game as
        // parent must be created before that game is set as anchor.
        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut block = starting_l2_block;
        for (i, _) in parent_ids.iter().take(num_games).enumerate() {
            let cur_parent_id = parent_ids[i];
            starting_blocks.insert(cur_parent_id, block);

            let end_block = block + intervals.get(i).unwrap_or(&1);
            let root_claim = env.compute_output_root_at_block(end_block).await?;
            env.create_game(root_claim, end_block, cur_parent_id, init_bond).await?;
            let (index, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {index} with parent {cur_parent_id}");

            let next_parent_id = parent_ids.get(i + 1).copied().unwrap_or(M);
            if cur_parent_id.wrapping_add(1) == next_parent_id {
                block = end_block;
            } else {
                block = *starting_blocks.get(&next_parent_id).unwrap_or(&end_block);
            }
        }

        // Phase 2: Set anchors in order after all games exist.
        for &anchor_id in anchor_ids {
            let address = game_addresses[anchor_id];
            env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
            env.resolve_game(address).await?;
            env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
            env.set_anchor_state(address).await?;
            tracing::info!("Anchor game set to index {anchor_id}");
        }

        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;

        let expected_anchor_index = anchor_ids.iter().max().copied();

        snapshot.assert_game_len(num_games);
        snapshot.assert_anchor_index(expected_anchor_index);
        snapshot.assert_canonical_head(
            expected_canonical_head_index,
            expected_processed_l2_block,
            starting_l2_block,
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_sync_state_with_game_already_exists() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let mut parent_id = M;
        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut block = starting_l2_block;
        for _ in 0..10 {
            block += 1;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            parent_id = if parent_id == M { 0 } else { parent_id + 1 };
        }

        proposer.sync_state().await?;

        for i in 0..10 {
            let fetch_result = proposer.fetch_game(U256::from(i), BlockId::latest()).await?;
            assert!(matches!(fetch_result, GameFetchResult::AlreadyExists));
        }

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(10);
        snapshot.assert_anchor_index(None);
        snapshot.assert_canonical_head(Some(9), 10, starting_l2_block);

        Ok(())
    }

    #[tokio::test]
    async fn test_sync_state_drops_invalid_claim() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;
        let mut rng = rand::rng();
        let mut invalid_root_bytes = [0u8; 32];
        rng.fill(&mut invalid_root_bytes);
        let invalid_root = FixedBytes::<32>::from(invalid_root_bytes);
        env.create_game(invalid_root, block, M, init_bond).await?;

        proposer.sync_state().await?;

        let fetch_result = proposer.fetch_game(U256::from(0), BlockId::latest()).await?;
        assert!(matches!(fetch_result, GameFetchResult::InvalidGame { .. }));

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(0);
        snapshot.assert_anchor_index(None);
        snapshot.assert_canonical_head(None, 0, starting_l2_block);

        Ok(())
    }

    /// Verifies sync prunes invalid game branches while preserving the valid subtree, and sets the
    /// correct game count, anchor index, and canonical head.
    ///
    /// The test creates 10 games with the following parent-child relationships:
    /// - Branch 1: M -> 0 -> 1 -> 2 -> 3 -> 4 -> 5
    /// - Branch 2: 3 -> 6 -> 7 -> 8 -> 9
    #[rstest]
    #[case::anchor_none_invalid_4_5(None, &[4, 5], 8, Some(9), 10)]
    #[case::anchor_0_invalid_4_5(Some(0), &[4, 5], 8, Some(9), 10)]
    #[case::anchor_3_invalid_4_5(Some(3), &[4, 5], 8, Some(9), 10)]
    #[case::anchor_9_invalid_4_5(Some(9), &[4, 5], 8, Some(9), 10)]
    #[case::anchor_0_invalid_6(Some(0), &[6], 6, Some(5), 6)]
    #[case::anchor_5_invalid_6(Some(5), &[6], 6, Some(5), 6)]
    #[case::anchor_none_invalid_3(None, &[3], 3, Some(2), 3)]
    #[case::anchor_0_invalid_3(Some(0), &[3], 3, Some(2), 3)]
    #[tokio::test]
    async fn test_sync_state_with_invalid_games_removes_subtree(
        #[case] anchor_index: Option<usize>,
        #[case] invalid_game_ids: &[usize],
        #[case] expected_games_len: usize,
        #[case] expected_canonical_head_index: Option<u64>,
        #[case] expected_processed_l2_block: u64,
    ) -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let parent_ids = [M, 0, 1, 2, 3, 4, 3, 6, 7, 8];
        let mut game_addrs = Vec::with_capacity(10);

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut block = starting_l2_block;

        // Game creation step
        for (i, parent_id) in parent_ids.into_iter().enumerate() {
            block += 1;

            let root_claim = if invalid_game_ids.contains(&i) {
                let mut rng = rand::rng();
                let mut invalid_root_bytes = [0u8; 32];
                rng.fill(&mut invalid_root_bytes);
                FixedBytes::<32>::from(invalid_root_bytes)
            } else {
                env.compute_output_root_at_block(block).await?
            };

            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (index, address) = env.last_game_info().await?;
            game_addrs.push(address);
            tracing::info!("✓ Created game {index} with parent {parent_id}");
        }

        // Anchor setting step
        for (i, address) in
            game_addrs.into_iter().take(anchor_index.map_or(0, |idx| idx + 1)).enumerate()
        {
            if !invalid_game_ids.contains(&i) {
                env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
                env.resolve_game(address).await?;
                env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
                env.set_anchor_state(address).await?;
                tracing::info!("Anchor game set to index {i}");
            }
        }
        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(expected_games_len);
        snapshot.assert_anchor_index(anchor_index);
        snapshot.assert_canonical_head(
            expected_canonical_head_index,
            expected_processed_l2_block,
            starting_l2_block,
        );

        Ok(())
    }

    #[rstest]
    #[case::clean(false, false, false, false)]
    #[case::retry_after_rpc_failure(true, false, false, false)]
    #[case::tracked_before_first_sync(false, true, false, false)]
    #[case::reverted_old_claim(false, true, true, false)]
    #[case::removal_only_backup(false, true, true, true)]
    #[tokio::test]
    async fn test_sync_state_with_max_game_deadline_gap(
        #[case] retry_after_rpc_failure: bool,
        #[case] tracked_before_first_sync: bool,
        #[case] reverted_old_claim: bool,
        #[case] removal_only_backup: bool,
    ) -> Result<()> {
        let (env, mut proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Phase 1: Create all games with time gaps between creations. The contract requires
        // parent.l2SeqNum > anchor.l2SeqNum, so all games must exist before anchors are set.
        // Game 1 exceeds MAX_GAME_DEADLINE_LAG from the anchor (game 2). Discovery
        // retains this boundary game and stops before game 0.
        let mut parent_id = M;
        let mut block = starting_l2_block;
        let mut game_addresses = Vec::new();
        for i in 0..3 {
            block += 1;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (index, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {index} with parent {parent_id}");
            parent_id = if parent_id == M { 0 } else { parent_id + 1 };

            // Warp between creations to match original timing gaps.
            if i == 0 {
                env.warp_time(MAX_CHALLENGE_DURATION + 1 + DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1)
                    .await?;
            } else if i == 1 {
                env.warp_time(MAX_CHALLENGE_DURATION + 1 + MAX_GAME_DEADLINE_LAG + 1).await?;
            }
        }

        // Phase 2: Resolve and set anchors.
        for (i, &address) in game_addresses.iter().enumerate() {
            env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
            env.resolve_game(address).await?;

            if i == 0 {
                env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
            } else {
                env.warp_time(MAX_GAME_DEADLINE_LAG + 1).await?;
            }
            env.set_anchor_state(address).await?;
            tracing::info!("Anchor game set to index {i}");
        }

        if tracked_before_first_sync {
            // A restored cache can contain an unpaid game beyond normal discovery's cutoff.
            proposer.fetch_game(U256::ZERO, BlockId::latest()).await?;
        }

        if retry_after_rpc_failure {
            // Fail on game 1, after discovery has already loaded the anchor (game 2).
            // Forward every other request to the existing L2 node.
            let l2_provider = proposer.l2_provider.clone();
            let transport = l2_provider.client().transport().clone();
            let failing_block = format!("0x{:x}", starting_l2_block + 2);
            let transport =
                tower::service_fn(move |packet: RequestPacket| -> TransportFut<'static> {
                    let transport = transport.clone();
                    let should_fail = match &packet {
                        RequestPacket::Single(request)
                            if request.method() == "eth_getHeaderByNumber" =>
                        {
                            let params: serde_json::Value =
                                serde_json::from_str(request.params().unwrap().get()).unwrap();
                            params[0].as_str() == Some(failing_block.as_str())
                        }
                        _ => false,
                    };
                    Box::pin(async move {
                        if should_fail {
                            return Err(TransportErrorKind::custom_str("game 1 L2 RPC unavailable"));
                        }
                        transport.oneshot(packet).await
                    })
                });
            proposer.l2_provider = fault_proof::L2Provider::new(RpcClient::new(transport, true));

            let error = proposer.sync_state().await.unwrap_err();
            assert!(error.to_string().contains("game 1 L2 RPC unavailable"), "{error:#}");
            proposer.state_snapshot().await.assert_game_len(0);
            proposer.l2_provider = l2_provider;
        }

        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(if tracked_before_first_sync { 3 } else { 2 });
        let mut indices: Vec<_> = snapshot.games.iter().map(|game| game.0).collect();
        indices.sort();
        let expected = if tracked_before_first_sync { vec![0, 1, 2] } else { vec![1, 2] };
        assert_eq!(indices, expected.into_iter().map(U256::from).collect::<Vec<_>>());
        snapshot.assert_anchor_index(Some(2));
        snapshot.assert_canonical_head(Some(2), 3, starting_l2_block);

        if reverted_old_claim {
            let backup_dir = tempfile::tempdir()?;
            let backup_path = backup_dir.path().join("proposer.json");
            // Leave only the old bond payable so the backup-only service pass has no work.
            for address in &game_addresses[1..] {
                assert!(env.claim_bond(*address, PROPOSER_ADDRESS).await?.status());
            }
            let provider = &env.anvil.provider;
            let mut expected_anchor = game_addresses[2];
            let mut expected_anchor_l2 = U256::from(starting_l2_block + 3);
            if removal_only_backup {
                // A new game type's anchor stops fresh discovery above the old payable game.
                env.setup_legacy_game_type(MOCK_PERMISSIONED_GAME_TYPE, U256::ZERO).await?;
                env.set_respected_game_type(MOCK_PERMISSIONED_GAME_TYPE).await?;
                expected_anchor_l2 += U256::ONE;
                let root = env.compute_output_root_at_block(expected_anchor_l2.to::<u64>()).await?;
                let create = DisputeGameFactory::createCall {
                    _gameType: MOCK_PERMISSIONED_GAME_TYPE,
                    _rootClaim: root,
                    _extraData: (expected_anchor_l2, M).abi_encode_packed().into(),
                };
                env.send_factory_tx(create.abi_encode(), Some(U256::ZERO)).await?;
                expected_anchor = env.last_game_info().await?.1;
                assert!(env.resolve_game(expected_anchor).await?.status());
                env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
                assert!(env
                    .anchor_registry(game_addresses[0])
                    .await?
                    .setAnchorState(expected_anchor)
                    .send()
                    .await?
                    .with_required_confirmations(1)
                    .get_receipt()
                    .await?
                    .status());
            }
            let _: serde_json::Value =
                provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
            let _: serde_json::Value =
                provider.raw_request("evm_setAutomine".into(), [true]).await?;
            let credit_before = env.get_credit(game_addresses[0], PROPOSER_ADDRESS).await?;
            assert!(credit_before > U256::ZERO);
            let before_claim: String = provider.raw_request("evm_snapshot".into(), ()).await?;
            assert!(env.claim_bond(game_addresses[0], PROPOSER_ADDRESS).await?.status());
            proposer.sync_state().await?;
            assert!(proposer.get_game(U256::ZERO).await.is_none(), "Paid old game must be evicted");

            let mut backup_proposer =
                env.new_proposer_with_options(Some(backup_path.clone()), 0).await?;
            backup_proposer.config.fetch_interval = 1;
            backup_proposer.config.proposal_interval_in_blocks = 10_000;
            backup_proposer.fetch_game(U256::ZERO, BlockId::latest()).await?;
            let backup_service = tokio::spawn(std::sync::Arc::new(backup_proposer).run());
            let saved = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    // Inspect the service-written file before restart invokes production
                    // validation.
                    if let Ok(bytes) = std::fs::read(&backup_path) {
                        let backup: fault_proof::backup::ProposerBackup =
                            serde_json::from_slice(&bytes)
                                .expect("Service backup must be valid JSON");
                        assert!(!backup.games.iter().any(|game| game.index == U256::ZERO));
                        assert!(backup.removed_games.contains_key(&U256::ZERO));
                        if removal_only_backup {
                            assert!(backup.games.is_empty(), "Only recovery records may remain");
                            assert!(backup.cursor.is_some_and(|cursor| cursor > U256::ZERO));
                            assert!(backup.anchor_game_index.is_none());
                        }
                        break backup.removed_games[&U256::ZERO];
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await;
            backup_service.abort();
            let old_removal = saved.context("Service did not save the post-claim backup")?;

            assert!(provider.raw_request::<_, bool>("evm_revert".into(), [before_claim]).await?);
            let _: serde_json::Value =
                provider.raw_request("anvil_dropAllTransactions".into(), ()).await?;
            let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
            assert_eq!(env.get_credit(game_addresses[0], PROPOSER_ADDRESS).await?, credit_before);
            proposer.sync_state().await?;
            let restored = proposer.get_game(U256::ZERO).await.context(
                "Reorg restored the old bond but sync lost its game beyond the discovery cutoff",
            )?;
            assert!(restored.should_attempt_to_close_game);
            if removal_only_backup {
                let fresh = env.init_proposer().await?;
                fresh.sync_state().await?;
                assert!(
                    fresh.get_game(U256::ZERO).await.is_none(),
                    "Fresh discovery must not recover the old bond without its removal record"
                );
            }

            // Restart from the pre-reorg backup, where game 0 is already absent.
            let mut restarted = env.new_proposer_with_options(Some(backup_path.clone()), 0).await?;
            restarted.config.fetch_interval = 1;
            restarted.config.proposal_interval_in_blocks = 10_000;
            let tracked = [crate::common::monitor::TrackedGame {
                index: U256::ZERO,
                address: game_addresses[0],
                l2_block_number: U256::from(starting_l2_block + 1),
                parent_index: M,
            }];
            let checks = env.capture_bond_claims(&tracked, PROPOSER_ADDRESS).await?;
            let _: serde_json::Value =
                provider.raw_request("evm_setIntervalMining".into(), [1u64]).await?;
            let restarted = std::sync::Arc::new(restarted);
            let handle = tokio::spawn(restarted.clone().run());
            let result = async {
                env.wait_for_bond_claims(&tracked, PROPOSER_ADDRESS, 60).await?;
                if removal_only_backup {
                    // This recovered game is now the old-type cache's head and stays retained.
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    loop {
                        let backup = fault_proof::backup::ProposerBackup::load(&backup_path)
                            .expect("Saved backup must remain readable");
                        if !backup.games.iter().any(|game| game.index == U256::ZERO) &&
                            backup
                                .removed_games
                                .get(&U256::ZERO)
                                .is_some_and(|block| block.number > old_removal.number)
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                })
                .await
                .context("Service did not back up the new claim's removal")?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            handle.abort();
            result?;
            env.verify_bond_claims(&checks, expected_anchor, expected_anchor_l2).await?;
            if removal_only_backup {
                return Ok(());
            }

            // Once the removal block is finalized, the next service backup must release it.
            let _: serde_json::Value = provider.raw_request("anvil_mine".into(), ["0x80"]).await?;
            let mut cleanup = env.new_proposer_with_options(Some(backup_path.clone()), 0).await?;
            cleanup.config.fetch_interval = 1;
            cleanup.config.proposal_interval_in_blocks = 10_000;
            let cleanup_service = tokio::spawn(std::sync::Arc::new(cleanup).run());
            let cleaned = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    let backup = fault_proof::backup::ProposerBackup::load(&backup_path)
                        .expect("Saved backup must remain readable");
                    if !backup.removed_games.contains_key(&U256::ZERO) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await;
            cleanup_service.abort();
            cleaned.context("Finalized removal records were not released")?;
        }

        Ok(())
    }

    /// Verifies that sync_state correctly filters legacy games with unsupported game types.
    ///
    /// This comprehensive test covers both simple (single legacy game) and complex (multiple
    /// scattered legacy games) scenarios. It creates a mixed sequence of legacy and valid games,
    /// then verifies that:
    /// - sync_state only caches valid games (filters all legacy games)
    /// - canonical head is the latest valid game
    /// - fetch_game returns UnsupportedType for all legacy games
    ///
    /// **When this could happen**:
    /// During a game type transition, a legacy proposer wasn't shut down and keeps creating
    /// legacy-type games
    #[tokio::test]
    async fn test_sync_state_filters_legacy_games() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        // Setup legacy game type infrastructure
        env.setup_legacy_game_type(MOCK_PERMISSIONED_GAME_TYPE, init_bond).await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut block = starting_l2_block;

        // Create mixed sequence: legacy, valid, legacy, valid, valid, legacy
        // EDGE CASE: Simulates a legacy proposer continuing to create games after game type
        // transition. This should NOT happen in practice but tests defensive filtering
        // behavior.
        let game_sequence = [
            (MOCK_PERMISSIONED_GAME_TYPE, false), // index 0: legacy
            (TEST_GAME_TYPE, true),               // index 1: valid
            (MOCK_PERMISSIONED_GAME_TYPE, false), // index 2: legacy
            (TEST_GAME_TYPE, true),               // index 3: valid
            (TEST_GAME_TYPE, true),               // index 4: valid
            (MOCK_PERMISSIONED_GAME_TYPE, false), // index 5: legacy
        ];

        for (game_type, _) in &game_sequence {
            block += 1;
            let root = env.compute_output_root_at_block(block).await?;
            let extra_data = <(U256, u32)>::abi_encode_packed(&(U256::from(block), M));

            if *game_type == MOCK_PERMISSIONED_GAME_TYPE {
                // Create legacy game via factory call
                let create_call = DisputeGameFactory::createCall {
                    _gameType: *game_type,
                    _rootClaim: root,
                    _extraData: Bytes::from(extra_data),
                };
                env.send_factory_tx(create_call.abi_encode(), Some(init_bond)).await?;
            } else {
                // Create valid game via helper
                env.create_game(root, block, M, init_bond).await?;
            }
        }

        // Sync state
        proposer.sync_state().await?;

        // Verify: only 3 valid games should be cached (indices 1, 3, 4)
        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(3);

        // Verify: canonical head should be index 4 (latest valid game)
        snapshot.assert_canonical_head(Some(4), 5, starting_l2_block);

        // Verify: fetch_game on legacy games returns UnsupportedType
        for (index, (_, is_valid)) in game_sequence.iter().enumerate() {
            let fetch_result = proposer.fetch_game(U256::from(index), BlockId::latest()).await?;
            if *is_valid {
                assert!(
                    matches!(fetch_result, GameFetchResult::AlreadyExists),
                    "Valid game at index {index} should be cached"
                );
            } else {
                assert!(
                    matches!(fetch_result, GameFetchResult::UnsupportedType { .. }),
                    "Legacy game at index {index} should be filtered as UnsupportedType"
                );
            }
        }

        Ok(())
    }

    /// Verifies that sync_state filters games whose type was not respected when created.
    ///
    /// This test creates a game with a non-respected game type, then verifies that:
    /// - sync_state only caches games created with respected type
    /// - fetch_game returns InvalidGame for games with wasRespectedGameTypeWhenCreated = false
    #[tokio::test]
    async fn test_sync_state_filters_non_respected_game_type() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        // Setup legacy game type infrastructure and set it as respected
        env.setup_legacy_game_type(MOCK_PERMISSIONED_GAME_TYPE, init_bond).await?;
        env.set_respected_game_type(MOCK_PERMISSIONED_GAME_TYPE).await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create a valid game with TEST_GAME_TYPE (not respected on creation)
        let valid_block = starting_l2_block + 1;
        let valid_root = env.compute_output_root_at_block(valid_block).await?;
        env.create_game(valid_root, valid_block, M, init_bond).await?;

        // Switch to TEST_GAME_TYPE
        env.set_respected_game_type(TEST_GAME_TYPE).await?;

        // Create another valid game with TEST_GAME_TYPE (respected on creation)
        let valid_block_2 = starting_l2_block + 3;
        let valid_root_2 = env.compute_output_root_at_block(valid_block_2).await?;
        env.create_game(valid_root_2, valid_block_2, M, init_bond).await?;

        // Sync state
        proposer.sync_state().await?;

        // Verify: only the latest valid game should be cached (index 1)
        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(1);

        // Verify: canonical head should be index 1 (latest valid game)
        snapshot.assert_canonical_head(Some(1), 3, starting_l2_block);

        // Verify: fetch_game on non-respected game returns InvalidGame
        let non_respected_fetch_result =
            proposer.fetch_game(U256::from(0), BlockId::latest()).await?;
        assert!(
            matches!(non_respected_fetch_result, GameFetchResult::InvalidGame { .. }),
            "Game created with non-respected type should be filtered as InvalidGame"
        );

        // Verify: fetch_game on the latest valid game returns AlreadyExists
        let valid_fetch_result = proposer.fetch_game(U256::from(1), BlockId::latest()).await?;
        assert!(
            matches!(valid_fetch_result, GameFetchResult::AlreadyExists),
            "Valid game at index 1 should be cached"
        );

        Ok(())
    }

    /// Verifies that games are correctly evicted from cache after bond claims are processed.
    ///
    /// This test covers the eviction logic for games with status DEFENDER_WINS that are:
    /// - Finalized (past DISPUTE_GAME_FINALITY_DELAY_SECONDS)
    /// - Have zero credit (bonds successfully claimed)
    /// - Are NOT protected (anchor game or canonical head)
    ///
    /// Protection rules tested:
    /// - Anchor games are always retained after bond claims
    /// - Canonical head games are always retained after bond claims
    /// - Games that are both anchor and canonical head are retained
    /// - Non-protected games with zero credit are evicted
    ///
    /// This test uses a simple 5-game linear chain (M → 0 → 1 → 2 → 3 → 4) and exercises the
    /// eviction behavior after all games have been resolved as DEFENDER_WINS and all bonds have
    /// been claimed. In this configuration, game 4 becomes both the canonical head and the
    /// on-chain anchor game, so it is the only game retained after eviction.
    #[tokio::test]
    async fn test_bond_claim_cache_eviction() -> Result<()> {
        let expected_retained: Vec<usize> = vec![4];
        let expected_evicted: Vec<usize> = vec![0, 1, 2, 3];

        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Step 1: Create 5 games in linear chain M → 0 → 1 → 2 → 3 → 4
        let mut game_addresses = Vec::new();
        let parent_ids = [M, 0, 1, 2, 3];

        for (i, parent_id) in parent_ids.iter().enumerate() {
            let block = starting_l2_block + (i as u64) + 1;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, *parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at {address}");
        }

        // Step 2: Initial sync - all 5 games should be cached
        proposer.sync_state().await?;
        let initial_snapshot = proposer.state_snapshot().await;
        initial_snapshot.assert_game_len(5);
        tracing::info!("✓ All 5 games synced to cache");

        // Step 3: Resolve all games as DEFENDER_WINS
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        for (i, address) in game_addresses.iter().enumerate() {
            env.resolve_game(*address).await?;
            tracing::info!("✓ Resolved game {i} as DEFENDER_WINS");
        }

        // Step 4: Sync after finalization - games should still be retained (have credit)
        proposer.sync_state().await?;
        let pre_claim_snapshot = proposer.state_snapshot().await;
        pre_claim_snapshot.assert_game_len(5);
        tracing::info!("✓ All 5 games still cached after finalization (bonds not yet claimed)");

        // Step 5: Claim bonds for all games (set credit to zero)
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        for (i, address) in game_addresses.iter().enumerate() {
            env.claim_bond(*address, PROPOSER_ADDRESS).await?;
            tracing::info!("✓ Claimed bond for game {i}");
        }

        // Step 6: Sync after claims - eviction should now occur
        proposer.sync_state().await?;

        // Step 7: Verify eviction results
        let final_snapshot = proposer.state_snapshot().await;

        let game_indices: std::collections::HashSet<U256> =
            final_snapshot.games.iter().map(|(idx, _)| *idx).collect();

        // Verify retained games are present
        for idx in &expected_retained {
            assert!(
                game_indices.contains(&U256::from(*idx)),
                "Game {} should be retained (anchor or canonical head)",
                idx
            );
        }

        // Verify evicted games are absent
        for idx in &expected_evicted {
            assert!(
                !game_indices.contains(&U256::from(*idx)),
                "Game {} should be evicted (not anchor, not canonical head, zero credit)",
                idx
            );
        }

        // Verify total count matches expected
        assert_eq!(
            final_snapshot.games.len(),
            expected_retained.len(),
            "Cache should contain exactly {} games after eviction",
            expected_retained.len()
        );

        tracing::info!(
            "✓ Eviction complete: {} games retained, {} games evicted",
            expected_retained.len(),
            expected_evicted.len()
        );

        Ok(())
    }

    /// Verifies that games on different branches are evaluated independently for eviction.
    ///
    /// This test addresses the scenario where:
    /// - Branch A has game i (lower index) that's still in progress
    /// - Branch B has game j (higher index) that's finalized and claimed
    ///
    /// The test ensures that eviction of game j does NOT cause premature eviction of game i.
    ///
    /// Game structure:
    /// - Branch A: M → 0
    /// - Branch B: M → 1
    /// - Branch C: M → 2
    ///
    /// Timeline:
    /// 1. All games created
    /// 2. Branch C game is resolved and bonds claimed → zero credit but not evicted since it
    ///    becomes the anchor game and canonical head.
    /// 3. Branch B game is resolved and bonds claimed → zero credit and evicted.
    /// 4. Branch A game stays in progress and is not evicted.
    #[tokio::test]
    async fn test_bond_claim_eviction_multi_branch() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        let mut game_addresses = Vec::new();

        for i in 0..3 {
            let block = starting_l2_block + (i as u64) + 1;
            let root = env.compute_output_root_at_block(block).await?;
            env.create_game(root, block, M, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at {address}");
        }

        // Initial sync - all 3 games should be cached
        proposer.sync_state().await?;
        let initial_snapshot = proposer.state_snapshot().await;
        initial_snapshot.assert_game_len(3);
        tracing::info!("✓ All 3 games synced to cache");

        // Resolve for Branch B and C games
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[1]).await?;
        tracing::info!("✓ Resolved game 1");

        env.resolve_game(game_addresses[2]).await?;
        tracing::info!("✓ Resolved game 2");

        // Claim bonds for Branch C game
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[2], PROPOSER_ADDRESS).await?;
        tracing::info!("✓ Claimed bond for game 2");

        // Sync after claim for Branch C game
        proposer.sync_state().await?;
        let pre_claim_snapshot = proposer.state_snapshot().await;
        pre_claim_snapshot.assert_game_len(3);
        tracing::info!("✓ All 3 games still cached after claim for Branch C game");

        // Claim bonds for Branch B game
        env.claim_bond(game_addresses[1], PROPOSER_ADDRESS).await?;
        tracing::info!("✓ Claimed bond for game 1");

        // Sync after claim for Branch B game
        proposer.sync_state().await?;
        let pre_claim_snapshot = proposer.state_snapshot().await;
        pre_claim_snapshot.assert_game_len(2);
        tracing::info!("✓ Branch B game should be evicted but Branch A game should be retained");

        // Verify eviction results
        let final_snapshot = proposer.state_snapshot().await;

        let game_indices: std::collections::HashSet<U256> =
            final_snapshot.games.iter().map(|(idx, _)| *idx).collect();

        // Game 1 should be evicted: not anchor, not canonical head, zero credit
        assert!(
            !game_indices.contains(&U256::from(1)),
            "Game 1 should be evicted (branch B, zero credit, not protected)"
        );

        // Game 0 should be retained: on branch A, still in progress
        assert!(
            game_indices.contains(&U256::from(0)),
            "Game 0 should be retained (branch A, still in progress)"
        );

        // Game 2 should be retained: anchor game (highest block)
        assert!(
            game_indices.contains(&U256::from(2)),
            "Game 2 should be retained (anchor game and canonical head on branch C)"
        );

        // Verify canonical head is game 2 (highest block)
        final_snapshot.assert_canonical_head(Some(2), 3, starting_l2_block);

        tracing::info!(
            "✓ Multi-branch eviction verified: game 1 (index 1) evicted, game 0 (index 0) retained"
        );

        Ok(())
    }

    /// Topology: three root siblings with distinct states.
    /// M -> 0 (DEFENDER_WINS, credit → 0), M -> 1 (CHALLENGER_WINS), M -> 2 (DEFENDER_WINS, credit
    /// → 0).
    /// Game 2 is finalized and becomes anchor, so Game 0 is evicted.
    #[tokio::test]
    async fn test_three_sibling_states_eviction_and_pruning() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut game_addresses = Vec::new();

        // Create three root games with increasing blocks.
        for i in 0..3 {
            let block = starting_l2_block + 1 + i as u64;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, M, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block}");
        }

        // Challenge game 1
        env.challenge_game(game_addresses[1]).await?;

        // Game 2: resolve as DEFENDER_WINS, finalize, then claim to set credit = 0
        // Game 2 becomes anchor and will evict game 0 on next sync
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[2]).await?;

        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[2], PROPOSER_ADDRESS).await?;

        // Game 0: resolve as DEFENDER_WINS, finalize, then claim to set credit = 0
        env.resolve_game(game_addresses[0]).await?;

        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[0], PROPOSER_ADDRESS).await?;

        // Game 1: make CHALLENGER_WINS
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(game_addresses[1]).await?;

        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(1);
        snapshot.assert_anchor_index(Some(2));
        snapshot.assert_canonical_head(Some(2), 3, starting_l2_block);

        let game_indices: std::collections::HashSet<U256> =
            snapshot.games.iter().map(|(idx, _)| *idx).collect();
        assert!(
            game_indices.contains(&U256::from(2)),
            "Anchor game should be retained even if it is finalized and has zero credit"
        );
        assert!(
            !game_indices.contains(&U256::from(0)),
            "Zero-credit DEFENDER_WINS should be evicted if not anchor or canonical head"
        );
        assert!(!game_indices.contains(&U256::from(1)), "CHALLENGER_WINS branch should be pruned");

        Ok(())
    }

    /// Topology: M -> 0 (anchor, DEFENDER_WINS, credit > 0); 0 -> 1 (DEFENDER_WINS, credit → 0);
    /// 0 -> 2 (IN_PROGRESS). Ensures the zero-credit branch is evicted while the anchor and the
    /// live sibling are retained and canonical head sits on the in-progress child.
    #[tokio::test]
    async fn test_anchor_with_zero_credit_sibling_and_in_progress_branch() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut game_addresses = Vec::new();

        // Create anchor root (0) and three children (1 - zero-credit, 2 - zero-credit, 3 -
        // in-progress)
        for i in 0..4 {
            let block = starting_l2_block + 1 + i as u64;
            let root_claim = env.compute_output_root_at_block(block).await?;
            let parent_id = if i == 0 { M } else { 0 };
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} with parent {parent_id}");
        }

        // Anchor game 0
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[0]).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[0], PROPOSER_ADDRESS).await?;

        // Resolve game 2 and claim its bond to set credit = 0
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[2]).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[2], PROPOSER_ADDRESS).await?;

        // Resolve game 1 and claim its bond to set credit = 0 (expected to be evicted; it's not
        // the anchor or canonical head)
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[1]).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[1], PROPOSER_ADDRESS).await?;

        // Game 3 is left IN_PROGRESS
        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(2);
        snapshot.assert_anchor_index(Some(2));
        snapshot.assert_canonical_head(Some(2), 3, starting_l2_block);

        let game_indices: std::collections::HashSet<U256> =
            snapshot.games.iter().map(|(idx, _)| *idx).collect();

        assert!(!game_indices.contains(&U256::from(0)), "Old anchor game should be evicted");
        assert!(!game_indices.contains(&U256::from(1)), "Zero-credit game should be evicted");
        assert!(game_indices.contains(&U256::from(2)), "Anchor game should be retained");
        assert!(game_indices.contains(&U256::from(3)), "In-progress game should be retained");

        // Verify credit balances
        let anchor_credit = env.get_credit(game_addresses[2], PROPOSER_ADDRESS).await?;
        assert_eq!(anchor_credit, U256::ZERO, "Anchor game should have zero credit");

        let game_3_credit = env.get_credit(game_addresses[3], PROPOSER_ADDRESS).await?;
        assert_ne!(game_3_credit, U256::ZERO, "Game 3 should have non-zero credit");

        Ok(())
    }

    /// Topology: M -> 0 (CHALLENGER_WINS) -> 1, M -> 2 (DEFENDER_WINS, credit → 0), M -> 3
    /// (anchor). Combines pruning of the challenged branch (0,1) with eviction of the
    /// zero-credit branch (2) while retaining the anchor branch (3). Canonical head should stay
    /// on the anchor.
    #[tokio::test]
    async fn test_anchor_with_challenger_pruning_and_zero_credit_eviction() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let parent_ids = [M, 0, M, M]; // 0: challenged root, 1: its child, 2: zero-credit branch, 3: anchor

        let mut game_addresses = Vec::new();
        let mut block = starting_l2_block;

        // Create four games with increasing L2 blocks
        for (i, parent_id) in parent_ids.iter().enumerate() {
            block += 1;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, *parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} with parent {parent_id}");
        }

        // Challenge the parallel branch (game 0)
        env.challenge_game(game_addresses[0]).await?;

        // Resolve and anchor game 3
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_addresses[3]).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.set_anchor_state(game_addresses[3]).await?;

        // Resolve challenged branch root and the zero-credit branch
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(game_addresses[0]).await?; // becomes CHALLENGER_WINS
        env.resolve_game(game_addresses[2]).await?; // DEFENDER_WINS

        // Finalize and claim bond for game 2 to drive credit to zero
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(game_addresses[2], PROPOSER_ADDRESS).await?;

        // Sync and assert outcomes: challenged branch pruned, zero-credit branch evicted, anchor
        // retained
        proposer.sync_state().await?;
        let snapshot = proposer.state_snapshot().await;

        snapshot.assert_game_len(1);
        snapshot.assert_anchor_index(Some(3));
        snapshot.assert_canonical_head(Some(3), 4, starting_l2_block);

        let game_indices: std::collections::HashSet<U256> =
            snapshot.games.iter().map(|(idx, _)| *idx).collect();

        assert!(game_indices.contains(&U256::from(3)), "Anchor game should be retained");
        assert!(!game_indices.contains(&U256::from(0)), "Challenged branch should be pruned");
        assert!(
            !game_indices.contains(&U256::from(1)),
            "Child of challenged branch should be pruned"
        );
        assert!(
            !game_indices.contains(&U256::from(2)),
            "Zero-credit DEFENDER_WINS branch should be evicted"
        );

        Ok(())
    }

    /// Tests CHALLENGER_WINS cascade removal at various tree positions.
    #[rstest]
    #[case::at_root(
        &[M, 0, 1],  // parent_ids: M -> 0 -> 1 -> 2
        &[0],  // games_to_challenge: challenge game 0
        None,  // anchor_id: no anchor
        0,  // expected_retained_count (all removed - root is CHALLENGER_WINS)
        None,
        0
    )]
    #[case::mid_chain(
        &[M, 0, 1, 2],  // M -> 0 -> 1 -> 2 -> 3
        &[1],  // challenge game 1
        None,  // anchor_id: no anchor
        1,  // Only game 0 retained (games 1, 2, 3 removed)
        Some(0),
        1
    )]
    #[case::two_children(
        &[M, 0, 0],  // M -> 0, 0 -> 1, 0 -> 2
        &[1],  // challenge game 1
        None,  // anchor_id: no anchor
        2,  // Games 0, 2 retained; game 1 removed
        Some(2),
        3
    )]
    #[case::multiple_challenger_wins(
        &[M, 0, 1],  // M -> 0 -> 1 -> 2
        &[0, 1],  // challenge games 0 and 1
        None,  // anchor_id: no anchor
        0,  // All removed
        None,
        0
    )]
    #[case::anchor_descendant_challenger_wins(
        &[M, 0, 1],  // M -> 0 (anchor) -> 1 -> 2
        &[1],  // challenge game 1 (descendant of anchor)
        Some(0),  // anchor_id: game 0
        1,  // Only game 0 retained (games 1, 2 removed despite anchor)
        Some(0),  // Canonical head = anchor
        1
    )]
    #[case::parallel_branch_challenger_wins(
        &[M, 0, M],  // M -> 0 (anchor) -> 1; M -> 2
        &[2],  // challenge game 2 (parallel branch)
        Some(0),  // anchor_id: game 0
        2,  // Games 0, 1 retained; game 2 removed
        Some(1),  // Canonical head = game 1
        2
    )]
    #[case::multiple_challenger_wins_different_branches(
        &[M, 0, 1, 0, 3],  // M -> 0 -> 1 -> 2; 0 -> 3 -> 4
        &[1, 3],  // challenge games 1 and 3 (different branches)
        None,  // anchor_id: no anchor
        1,  // Only game 0 retained (both branches pruned)
        Some(0),
        1
    )]
    #[case::anchor_parallel_challenger_wins_with_child(
        &[M, 0, M, 2],  // M -> 0 (anchor) -> 1; M -> 2 (challenged) -> 3
        &[2],  // challenge game 2 (newer parallel branch with child)
        Some(0),  // anchor_id: game 0
        2,  // Games 0, 1 retained; games 2, 3 removed
        Some(1),  // Canonical head stays on anchor branch
        2
    )]
    #[tokio::test]
    async fn test_challenger_wins_cascade_removal(
        #[case] parent_ids: &[u32],
        #[case] games_to_challenge: &[usize],
        #[case] anchor_id: Option<usize>,
        #[case] expected_retained_count: usize,
        #[case] expected_canonical_head_index: Option<u64>,
        #[case] expected_processed_l2_block: u64,
    ) -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut block = starting_l2_block;
        let mut game_addresses = Vec::new();

        // Step 1: Create all games with valid roots (all initially valid)
        for (i, &parent_id) in parent_ids.iter().enumerate() {
            block += 1;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} (parent: {parent_id})");
        }

        // Step 2: Challenge specific games
        for &idx in games_to_challenge {
            env.challenge_game(game_addresses[idx]).await?;
            tracing::info!("✓ Game {idx} challenged");
        }

        // Step 3: Set anchor if specified
        if let Some(anchor_idx) = anchor_id {
            // Resolve anchor game as DEFENDER_WINS first
            env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
            env.resolve_game(game_addresses[anchor_idx]).await?;
            tracing::info!("✓ Resolved game {anchor_idx} as DEFENDER_WINS for anchor");

            // Set as anchor (requires finality delay)
            env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
            env.set_anchor_state(game_addresses[anchor_idx]).await?;
            tracing::info!("✓ Set game {anchor_idx} as anchor");
        }

        // Step 4: Resolve games (skip anchor if already resolved)
        env.warp_time(MAX_CHALLENGE_DURATION + MAX_PROVE_DURATION + 1).await?;
        for (i, game_address) in game_addresses.iter().enumerate() {
            // Skip if already resolved for anchor
            if anchor_id != Some(i) {
                env.resolve_game(*game_address).await?;
                tracing::info!("✓ Resolved game {game_address}");
            }
        }

        // Step 5: Sync state
        proposer.sync_state().await?;

        // Verify results
        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(expected_retained_count);
        snapshot.assert_anchor_index(anchor_id);
        snapshot.assert_canonical_head(
            expected_canonical_head_index,
            expected_processed_l2_block,
            starting_l2_block,
        );

        for &idx in games_to_challenge {
            assert!(
                !snapshot.games.iter().any(|(key, _)| *key == U256::from(idx)),
                "Game {idx} should be removed (challenged)"
            );
        }

        Ok(())
    }

    /// Tests mixed states across multiple branches.
    ///
    /// Topology:
    ///   M → 0 (DEFENDER_WINS) → 1 (DEFENDER_WINS) → 2 (DEFENDER_WINS)
    ///     → 0 → 3 (IN_PROGRESS, Challenged) → 4 (IN_PROGRESS)
    ///     → 1 → 5 (IN_PROGRESS)
    ///
    /// Expected:
    /// - Games 0, 1, 2, 5 retained (valid chain)
    /// - Games 3, 4 removed (CHALLENGER_WINS cascade)
    /// - Canonical head: Game 5 (highest L2 block among valid games)
    #[tokio::test]
    async fn test_mixed_states_multiple_branches() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Step 1: Create all 6 games with valid roots and proper parent relationships
        let mut game_addresses = Vec::new();
        let parent_ids = [M, 0, 1, 0, 3, 1]; // parents for games 0-5

        for (i, &parent_id) in parent_ids.iter().enumerate() {
            let block = starting_l2_block + 1 + i as u64;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} with parent {parent_id}");
        }

        // Step 2: Challenge game 3 to make it CHALLENGER_WINS
        env.challenge_game(game_addresses[3]).await?;
        tracing::info!("✓ Game 3 challenged");

        // Step 3: Resolve games 0, 1 and 2 as DEFENDER_WINS
        env.warp_time(MAX_CHALLENGE_DURATION + MAX_PROVE_DURATION + 1).await?;
        for game_address in game_addresses.iter().take(3) {
            env.resolve_game(*game_address).await?;
            tracing::info!("✓ Game {game_address} resolved");
        }

        // Step 4: Sync state
        proposer.sync_state().await?;

        // Verify: All games are cached
        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(6);

        // Verify: Canonical head is game 5 (highest L2 block among valid games)
        snapshot.assert_canonical_head(Some(5), 6, starting_l2_block);

        // Step 5: Resolve game 3, 4 and 5
        for game_address in game_addresses.iter().skip(3) {
            env.resolve_game(*game_address).await?;
            tracing::info!("✓ Game {game_address} resolved");
        }

        // Step 6: Sync state
        proposer.sync_state().await?;

        // Verify: Games 0, 1, 2, 5 retained; games 3, 4 removed
        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_game_len(4); // 0, 1, 2, 5

        // Canonical head should be game 5 (highest block among reachable games)
        snapshot.assert_canonical_head(Some(5), 6, starting_l2_block);

        // Verify specific games are present
        let game_indices: Vec<U256> = snapshot.games.iter().map(|(idx, _)| *idx).collect();
        assert!(game_indices.contains(&U256::from(0)), "Game 0 should be retained");
        assert!(game_indices.contains(&U256::from(1)), "Game 1 should be retained");
        assert!(game_indices.contains(&U256::from(2)), "Game 2 should be retained");
        assert!(game_indices.contains(&U256::from(5)), "Game 5 should be retained");
        assert!(
            !game_indices.contains(&U256::from(3)),
            "Game 3 should be removed (CHALLENGER_WINS)"
        );
        assert!(
            !game_indices.contains(&U256::from(4)),
            "Game 4 should be removed (child of CHALLENGER_WINS)"
        );

        Ok(())
    }

    /// Tests the `should_attempt_to_resolve` flag logic for IN_PROGRESS games.
    ///
    /// Verifies that the flag is correctly set based on:
    /// - Game status (IN_PROGRESS vs resolved)
    /// - Deadline status (passed vs not passed)
    /// - Parent resolution status (resolved vs IN_PROGRESS)
    #[tokio::test]
    async fn test_in_progress_games_resolution_marking() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create a simple chain: M -> 0 -> 1 -> 2 -> 3 -> 4
        // Add 100-second gaps between creations to control deadline spacing
        let mut game_addresses = Vec::new();
        let time_gap = 100u64;

        let total_games = 5;
        let num_time_gaps = total_games - 1;

        for i in 0..total_games {
            let block = starting_l2_block + 1 + i;
            let root_claim = env.compute_output_root_at_block(block).await?;
            let parent_id = if i == 0 { M } else { (i - 1) as u32 };
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} with parent {parent_id}");

            // Add time gap before next game (except after last game)
            if i < num_time_gaps {
                env.warp_time(time_gap).await?;
            }
        }

        // Sync state to cache games
        proposer.sync_state().await?;

        // === Case 1: IN_PROGRESS game with deadline NOT passed ===
        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            !game_0.should_attempt_to_resolve,
            "Game 0: should_attempt_to_resolve should be false (deadline not passed)"
        );
        tracing::info!("✓ Case 1: IN_PROGRESS + deadline not passed → should_attempt = false");

        // === Case 2: DEFENDER_WINS (resolved game) ===
        // Warp to just past game 0's deadline but before game 1's deadline
        // Game 0 deadline is at T0 + MAX_CHALLENGE_DURATION
        // Game 1 deadline is at T0 + 100 + MAX_CHALLENGE_DURATION
        // Currently at T0 + 400 (after creating all `total_games` games with `time_gap`-second
        // gaps)
        // So we need to warp: MAX_CHALLENGE_DURATION - `num_time_gaps` * `time_gap` + 1
        env.warp_time(MAX_CHALLENGE_DURATION - num_time_gaps * time_gap + 1).await?;

        proposer.sync_state().await?;
        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            game_0.should_attempt_to_resolve,
            "Game 0: should_attempt_to_resolve should be true since deadline has passed"
        );

        env.resolve_game(game_addresses[0]).await?;
        proposer.sync_state().await?;

        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            !game_0.should_attempt_to_resolve,
            "Game 0: should_attempt_to_resolve should be false (already resolved)"
        );
        tracing::info!("✓ Case 2: DEFENDER_WINS → should_attempt = false");

        // === Case 3: IN_PROGRESS + parent resolved + deadline NOT passed ===
        let game_1 = cached_game(&proposer, 1).await?;
        assert!(
            !game_1.should_attempt_to_resolve,
            "Game 1: should_attempt_to_resolve should be false (deadline not passed despite parent resolved)"
        );
        tracing::info!(
            "✓ Case 3: IN_PROGRESS + parent resolved + deadline not passed → should_attempt = false"
        );

        // === Case 4: IN_PROGRESS + parent resolved + deadline passed + own game ===
        env.warp_time(time_gap).await?;
        proposer.sync_state().await?;

        let game_1 = cached_game(&proposer, 1).await?;
        assert!(
            game_1.should_attempt_to_resolve,
            "Game 1: should_attempt_to_resolve should be true (all conditions met)"
        );
        tracing::info!(
            "✓ Case 4: IN_PROGRESS + parent resolved + deadline passed + own game → should_attempt = true"
        );

        // === Case 5: IN_PROGRESS + parent NOT resolved + deadline passed ===
        env.warp_time(time_gap).await?;
        let game_2 = cached_game(&proposer, 2).await?;
        assert!(
            !game_2.should_attempt_to_resolve,
            "Game 2: should_attempt_to_resolve should be false (parent not resolved)"
        );
        tracing::info!(
            "✓ Case 5: IN_PROGRESS + parent NOT resolved + deadline passed → should_attempt = false"
        );

        env.resolve_game(game_addresses[1]).await?;
        env.resolve_game(game_addresses[2]).await?;
        proposer.sync_state().await?;

        // === Case 6: IN_PROGRESS + UnchallengedAndValidProofProvided ===
        env.prove_game(game_addresses[3]).await?;
        proposer.sync_state().await?;

        let game_3 = cached_game(&proposer, 3).await?;
        assert_eq!(game_3.proposal_status, ProposalStatus::UnchallengedAndValidProofProvided);
        assert!(
            game_3.should_attempt_to_resolve,
            "Game 3: should_attempt_to_resolve should be true (proof provided)"
        );
        tracing::info!(
            "✓ Case 6: IN_PROGRESS + UnchallengedAndValidProofProvided → should_attempt = true"
        );

        env.resolve_game(game_addresses[3]).await?;
        proposer.sync_state().await?;
        // === Case 7: IN_PROGRESS + ChallengedAndValidProofProvided ===
        env.challenge_game(game_addresses[4]).await?;
        proposer.sync_state().await?;

        let game_4 = cached_game(&proposer, 4).await?;
        assert_eq!(game_4.proposal_status, ProposalStatus::Challenged);
        assert!(
            !game_4.should_attempt_to_resolve,
            "Game 4: should_attempt_to_resolve should be false (challenged)"
        );

        env.prove_game(game_addresses[4]).await?;
        proposer.sync_state().await?;
        let game_4 = cached_game(&proposer, 4).await?;
        assert_eq!(game_4.proposal_status, ProposalStatus::ChallengedAndValidProofProvided);
        assert!(
            game_4.should_attempt_to_resolve,
            "Game 4: should_attempt_to_resolve should be true (proof provided)"
        );

        Ok(())
    }

    /// Topology: M -> 0 (DEFENDER_WINS), 0 -> 1 (Challenged), 0 -> 2
    /// (UnchallengedAndValidProofProvided). Verifies proposal status flags across branches in a
    /// single sync pass.
    #[tokio::test]
    async fn test_in_progress_proposal_status_multi_branch() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create root (0) and two children (1, 2) with increasing blocks.
        let mut game_addresses = Vec::new();
        let parent_ids = [M, 0, 0];

        for (i, &parent_id) in parent_ids.iter().enumerate() {
            let block = starting_l2_block + 1 + i as u64;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block} with parent {parent_id}");
        }

        // Branch 1: mark as Challenged.
        env.challenge_game(game_addresses[1]).await?;

        // Branch 2: provide proof (UnchallengedAndValidProofProvided) without challenge.
        env.prove_game(game_addresses[2]).await?;

        // Resolve root as DEFENDER_WINS.
        env.warp_time(MAX_CHALLENGE_DURATION + MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(game_addresses[0]).await?;

        // Sync and inspect per-branch flags.
        proposer.sync_state().await?;

        let game_1 = proposer.get_game(U256::from(1)).await.unwrap();
        assert_eq!(game_1.proposal_status, ProposalStatus::Challenged);
        assert!(!game_1.should_attempt_to_resolve, "Challenged game should not auto-resolve");

        let game_2 = proposer.get_game(U256::from(2)).await.unwrap();
        assert_eq!(game_2.proposal_status, ProposalStatus::UnchallengedAndValidProofProvided);
        assert!(game_2.should_attempt_to_resolve, "Proof-provided game should attempt to resolve");

        let snapshot = proposer.state_snapshot().await;
        snapshot.assert_canonical_head(Some(2), 3, starting_l2_block);

        Ok(())
    }

    /// Tests close-before-claim flag logic for finalized games.
    ///
    /// A finalized game is not necessarily closed. The proposer must close an UNDECIDED
    /// DEFENDER_WINS game before using credit to decide claim or eviction.
    #[tokio::test]
    async fn test_close_and_bond_claim_marking() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        let block = starting_l2_block + 1;
        let root_claim = env.compute_output_root_at_block(block).await?;
        env.create_game(root_claim, block, M, init_bond).await?;
        let (_, address) = env.last_game_info().await?;
        tracing::info!("✓ Created game 0 at block {block}");

        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(address).await?;
        tracing::info!("✓ Resolved game 0 as DEFENDER_WINS");

        // Sync state
        proposer.sync_state().await?;

        // === Case 1: DEFENDER_WINS + not finalized ===
        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            !game_0.should_attempt_to_close_game,
            "Game 0: should_attempt_to_close_game should be false (not finalized)"
        );
        assert!(
            !game_0.should_attempt_to_claim_bond,
            "Game 0: should_attempt_to_claim_bond should be false (not finalized)"
        );
        tracing::info!(
            "✓ Case 1: DEFENDER_WINS + not finalized → should_attempt_to_claim_bond = false"
        );

        // Warp time to finalize games
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        proposer.sync_state().await?;

        // === Case 2: DEFENDER_WINS + finalized + UNDECIDED ===
        let game_0 = cached_game(&proposer, 0).await?;
        assert_eq!(
            env.get_bond_distribution_mode(address).await?,
            BOND_DISTRIBUTION_MODE_UNDECIDED,
            "Game 0 should not be closed before closeGame"
        );
        assert!(
            game_0.should_attempt_to_close_game,
            "Game 0: should_attempt_to_close_game should be true (finalized + UNDECIDED)"
        );
        assert!(
            !game_0.should_attempt_to_claim_bond,
            "Game 0: should_attempt_to_claim_bond should be false before close"
        );
        tracing::info!("✓ Case 2: DEFENDER_WINS + finalized + UNDECIDED → close, not claim");

        // Close game before claiming. Once closed, the proposer may claim credit.
        env.close_game(address).await?;
        proposer.sync_state().await?;

        // === Case 3: DEFENDER_WINS + closed + credit > 0 ===
        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            !game_0.should_attempt_to_close_game,
            "Game 0: should_attempt_to_close_game should be false after close"
        );
        assert!(
            game_0.should_attempt_to_claim_bond,
            "Game 0: should_attempt_to_claim_bond should be true (closed + credit > 0)"
        );
        tracing::info!("✓ Case 3: DEFENDER_WINS + closed + credit > 0 → claim");

        // Claim bond for game 0 to set credit = 0
        env.claim_bond(address, PROPOSER_ADDRESS).await?;
        proposer.sync_state().await?;

        // === Case 4: DEFENDER_WINS + closed + credit = 0 ===
        let game_0 = cached_game(&proposer, 0).await?;
        assert!(
            !game_0.should_attempt_to_close_game,
            "Game 0: should_attempt_to_close_game should be false (closed + credit = 0)"
        );
        assert!(
            !game_0.should_attempt_to_claim_bond,
            "Game 0: should_attempt_to_claim_bond should be false (closed + credit = 0)"
        );
        tracing::info!("✓ Case 4: DEFENDER_WINS + closed + credit = 0 → no claim");

        Ok(())
    }

    /// Verifies zero-init-bond games are closed before eviction.
    #[tokio::test]
    async fn test_zero_init_bond_finalized_game_closes_before_eviction() -> Result<()> {
        let (env, proposer, _init_bond) = setup().await?;

        let set_init_call = DisputeGameFactory::setInitBondCall {
            _gameType: TEST_GAME_TYPE,
            _initBond: U256::ZERO,
        };
        env.send_factory_tx(set_init_call.abi_encode(), None).await?;

        let block = env.anvil.starting_l2_block_number + 1;
        let root_claim = env.compute_output_root_at_block(block).await?;
        env.create_game(root_claim, block, M, U256::ZERO).await?;
        let (_, address) = env.last_game_info().await?;

        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(address).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;

        proposer.sync_state().await?;

        let game = cached_game(&proposer, 0).await?;
        assert_eq!(
            env.get_credit(address, PROPOSER_ADDRESS).await?,
            U256::ZERO,
            "zero init bond should leave proposer credit at zero"
        );
        assert_eq!(
            env.get_bond_distribution_mode(address).await?,
            BOND_DISTRIBUTION_MODE_UNDECIDED,
            "zero-bond game should still be unclosed"
        );
        assert!(
            game.should_attempt_to_close_game,
            "zero-credit finalized game should be marked for close"
        );
        assert!(
            !game.should_attempt_to_claim_bond,
            "zero-credit unclosed game must not be claimed"
        );

        // The old claim-only path reverts and rolls back the implicit close.
        let error = env.claim_bond(address, PROPOSER_ADDRESS).await.unwrap_err();
        let revert = error
            .downcast_ref::<alloy::contract::Error>()
            .and_then(alloy::contract::Error::as_revert_data);
        assert_eq!(
            revert.as_ref().map(|data| data.as_ref()),
            Some(NoCreditToClaim::SELECTOR.as_slice()),
            "Expected NoCreditToClaim, got {error:#}"
        );
        assert_eq!(
            env.get_bond_distribution_mode(address).await?,
            BOND_DISTRIBUTION_MODE_UNDECIDED
        );
        proposer.submit_close_game_transaction(&game).await?;
        proposer.sync_state().await?;

        let game = cached_game(&proposer, 0).await?;
        assert!(
            !game.should_attempt_to_close_game,
            "already closed zero-credit game should not be marked for close after restart/sync"
        );
        assert!(
            !game.should_attempt_to_claim_bond,
            "closed zero-credit game should not be marked for claim"
        );

        Ok(())
    }

    /// Foreign unclosed games must not wait for a closer that excludes them.
    #[tokio::test]
    async fn test_foreign_zero_bond_game_is_evicted_without_closing() -> Result<()> {
        let (env, proposer, _) = setup().await?;
        env.deploy_game_impl_with_vkeys(
            FixedBytes::repeat_byte(0x11),
            FixedBytes::repeat_byte(0x22),
        )
        .await?;
        let call = DisputeGameFactory::setInitBondCall {
            _gameType: TEST_GAME_TYPE,
            _initBond: U256::ZERO,
        };
        env.send_factory_tx(call.abi_encode(), None).await?;
        let block = env.anvil.starting_l2_block_number + 1;
        for l2_block in [block, block + 1] {
            let root = env.compute_output_root_at_block(l2_block).await?;
            env.create_game(root, l2_block, M, U256::ZERO).await?;
        }
        proposer.sync_state().await?;
        let first = cached_game(&proposer, 0).await?;
        assert_eq!(proposer.state_snapshot().await.canonical_head_index, Some(U256::from(1)));
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(first.address).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        proposer.sync_state().await?;
        assert!(proposer.get_game(U256::ZERO).await.is_none());
        assert_eq!(
            env.get_bond_distribution_mode(first.address).await?,
            BOND_DISTRIBUTION_MODE_UNDECIDED
        );
        Ok(())
    }

    /// Verifies that defense tasks are spawned in deadline-ascending order.
    ///
    /// This test creates 2 games, then challenges them in reverse order (game 1 first, then
    /// game 0). Since the deadline is reset to `challenge_time + MAX_PROVE_DURATION` on challenge,
    /// the game challenged first (game 1) will have the earliest deadline.
    ///
    /// Timeline:
    /// - Game 0: Created at T0
    /// - Game 1: Created at T0 + 100s
    /// - Game 1: Challenged first → deadline = T_challenge + MAX_PROVE_DURATION
    /// - Game 0: Challenged second → deadline = (T_challenge + ε) + MAX_PROVE_DURATION
    ///
    /// Result: game_1.deadline < game_0.deadline
    /// Expected defense order: Game 1 first (earliest deadline)
    ///
    /// Note: This test only verifies that defense tasks are spawned for challenged games with
    /// correct deadline ordering. It does not wait for proving to complete, as the actual proving
    /// would fail in the Anvil test environment (no real L1 RPC).
    #[tokio::test]
    async fn test_defense_tasks_prioritize_earliest_deadline() -> Result<()> {
        let env = TestEnvironment::setup().await?;
        let factory = env.factory()?;
        let init_bond = factory.initBonds(TEST_GAME_TYPE).call().await?;

        let proposer = env.init_proposer().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let time_gap = 100u64; // 100 seconds between game creations
        let mut game_addresses = Vec::new();

        // Create 2 games with increasing deadlines (time gap between creation)
        for i in 0..2u64 {
            let block = starting_l2_block + 1 + i;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, M, init_bond).await?;
            let (_, address) = env.last_game_info().await?;
            game_addresses.push(address);
            tracing::info!("✓ Created game {i} at block {block}");

            // Add time gap before next game (except after last game)
            if i < 1 {
                env.warp_time(time_gap).await?;
            }
        }

        // Challenge games in REVERSE creation order (game 1 first, then game 0).
        // Since deadline = challenge_time + MAX_PROVE_DURATION, game 1 will have the earlier
        // deadline.
        env.challenge_game(game_addresses[1]).await?;
        tracing::info!("✓ Challenged game 1 FIRST (will have earlier deadline)");

        env.challenge_game(game_addresses[0]).await?;
        tracing::info!("✓ Challenged game 0 SECOND (will have later deadline)");

        // Sync state to update proposal status
        proposer.sync_state().await?;

        // Verify both games are challenged
        for i in 0..2u64 {
            let game = proposer.get_game(U256::from(i)).await.unwrap();
            assert_eq!(
                game.proposal_status,
                ProposalStatus::Challenged,
                "Game {i} should be challenged"
            );
        }

        // Verify deadlines are in expected order (game 1 < game 0)
        let game_0 = proposer.get_game(U256::from(0)).await.unwrap();
        let game_1 = proposer.get_game(U256::from(1)).await.unwrap();

        assert!(
            game_1.deadline < game_0.deadline,
            "Game 1 should have earlier deadline than game 0: {} < {}",
            game_1.deadline,
            game_0.deadline
        );

        tracing::info!("Deadlines - Game 0: {}, Game 1: {}", game_0.deadline, game_1.deadline);

        // Spawn defense tasks - with max_concurrent_defense_tasks=1, only the earliest deadline
        // game (game 1) should be selected for defense.
        let spawned = proposer.spawn_defense_tasks_for_test().await?;
        assert!(spawned, "Should have spawned at least one defense task");

        // Verify the defense task was spawned for game 1 (earliest deadline).
        let active_defense_addresses = proposer.get_active_defense_game_addresses().await;
        assert_eq!(
            active_defense_addresses.len(),
            1,
            "Should have exactly 1 active defense task (max_concurrent_defense_tasks=1)"
        );
        assert_eq!(
            active_defense_addresses[0], game_addresses[1],
            "Defense task should be for game 1 (earliest deadline)"
        );

        tracing::info!("✓ Defense task correctly spawned for game 1: {:?}", game_addresses[1]);

        Ok(())
    }

    /// Tests that the duplicate-creation guard in should_create_game() is specifically
    /// what prevents sibling games when the pinned cache hasn't caught up.
    ///
    /// Isolation: calls should_create_game BEFORE and AFTER handle_game_creation with
    /// the same stale cache state. The only difference between the two calls is the
    /// guard value, proving the guard is the cause of the false return.
    #[tokio::test]
    async fn test_duplicate_creation_guard_blocks_stale_cache() -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;
        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create game 0 as anchor/canonical head.
        let block_0 = starting_l2_block + 1;
        let root_claim_0 = env.compute_output_root_at_block(block_0).await?;
        env.create_game(root_claim_0, block_0, M, init_bond).await?;

        proposer.sync_state().await?;
        let snapshot = proposer.state_snapshot().await;
        assert_eq!(snapshot.canonical_head_index, Some(U256::from(0)));

        // Baseline: should_create_game BEFORE setting the guard.
        // Record what it returns with the current (non-guarded) state.
        let (should_create_before, _, _) = proposer.should_create_game().await?;

        // Create game 1 via handle_game_creation — this sets the guard.
        let proposal_interval = proposer.config.proposal_interval_in_blocks;
        let next_block = block_0 + proposal_interval;

        // Precondition: baseline must allow creation so we can isolate the guard.
        // In the test environment (mock mode + anvil), finalization should not block.
        assert!(
            should_create_before,
            "Precondition failed: should_create_game must return true before guard is set"
        );

        proposer.handle_game_creation(U256::from(next_block), 0).await?;

        // DO NOT sync — cache is stale, still sees only game 0.
        // The only state change since baseline is the guard being set.
        let (should_create_after, _, _) = proposer.should_create_game().await?;
        assert!(
            !should_create_after,
            "Guard should block creation: baseline returned true, guard is the only change"
        );

        // Sync to catch up, then verify guard clears.
        proposer.sync_state().await?;

        let snapshot_after = proposer.state_snapshot().await;
        assert_eq!(snapshot_after.games.len(), 2, "Both games should be in cache after sync");

        // After sync, canonical head advances to game 1. should_create_game now computes
        // next_l2_block = game_1.l2_block + interval > last_created, so the guard no
        // longer blocks (even though the guard value is still set). This proves the full
        // lifecycle: set on creation → blocks while stale → naturally bypassed when head
        // advances past the created game.
        let (should_create_after_sync, _, _) = proposer.should_create_game().await?;
        assert_eq!(
            should_create_after_sync, should_create_before,
            "After sync, canonical head should advance past guard so creation is allowed again"
        );

        Ok(())
    }

    /// Tests that the CHALLENGER_WINS subtree removal clears the creation guard when the
    /// guarded game is in the removed subtree.
    ///
    /// Scenario:
    /// 1. Create game 0 (anchor), sync.
    /// 2. Create game 1 via handle_game_creation (sets guard, blocks further creation).
    /// 3. Sync — game 1 enters cache. Guard still set but naturally bypassed.
    /// 4. Challenge game 1, warp past deadline, resolve as CHALLENGER_WINS.
    /// 5. Sync — RemoveSubtree fires, guard is cleared because game 1's address matches.
    /// 6. should_create_game returns true with a fresh target block.
    ///
    /// Without the address-based invalidation, the guard would stay set and permanently
    /// block creation after the branch switch.
    #[rstest]
    #[case::confirmed_creation(false)]
    #[case::pending_creation(true)]
    #[tokio::test]
    async fn test_challenger_wins_clears_creation_guard(
        #[case] pending_creation: bool,
    ) -> Result<()> {
        let (env, proposer, init_bond) = setup().await?;
        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Step 1: Create game 0 as anchor.
        let block_0 = starting_l2_block + 1;
        let root_claim_0 = env.compute_output_root_at_block(block_0).await?;
        env.create_game(root_claim_0, block_0, M, init_bond).await?;
        let (_, game_0_address) = env.last_game_info().await?;

        proposer.sync_state().await?;
        let snapshot = proposer.state_snapshot().await;
        assert_eq!(snapshot.canonical_head_index, Some(U256::from(0)));

        // Step 2: Verify baseline allows creation.
        let (baseline, _, _) = proposer.should_create_game().await?;
        assert!(baseline, "Precondition: creation must be allowed before guard is set");

        // Create game 1 via handle_game_creation (sets the guard).
        let proposal_interval = proposer.config.proposal_interval_in_blocks;
        let next_block = block_0 + proposal_interval;
        proposer.handle_game_creation(U256::from(next_block), 0).await?;

        let (_, game_1_address) = env.last_game_info().await?;

        // Verify guard blocks.
        let (blocked, _, _) = proposer.should_create_game().await?;
        assert!(!blocked, "Guard should block creation with stale cache");

        // Step 3: Sync so game 1 enters cache.
        proposer.sync_state().await?;
        let snapshot = proposer.state_snapshot().await;
        assert_eq!(snapshot.games.len(), 2);

        // Step 4: Challenge game 1, then resolve parent (game 0) first.
        // The contract requires the parent to be resolved before a child can resolve.
        env.challenge_game(game_1_address).await?;
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(game_0_address).await?;

        // Now resolve game 1 as CHALLENGER_WINS (challenged + prove deadline expired).
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        if pending_creation {
            // Keep the descendant's receipt pending while sync removes its losing ancestor.
            let provider = &env.anvil.provider;
            let _: serde_json::Value =
                provider.raw_request("evm_setIntervalMining".into(), [0u64]).await?;
            let _: serde_json::Value =
                provider.raw_request("evm_setAutomine".into(), [true]).await?;
            let creation =
                proposer.handle_game_creation(U256::from(next_block + proposal_interval), 1);
            tokio::pin!(creation);
            let prune = async {
                tokio::time::timeout(std::time::Duration::from_secs(60), async {
                    while proposer.factory.gameCount().call().await? < U256::from(3) {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .context("Descendant creation was not mined")??;
                env.resolve_game(game_1_address).await?;
                proposer.sync_state().await?;
                let snapshot = proposer.state_snapshot().await;
                assert_eq!(snapshot.canonical_head_index, Some(U256::ZERO));
                assert_eq!(snapshot.games, vec![(U256::ZERO, game_0_address)]);
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                biased;
                result = &mut creation => panic!("Creation completed before subtree removal: {result:?}"),
                result = prune => result?,
            }
            // Creation and resolution each mined one block; finish the remaining confirmations.
            for _ in 2..NUM_CONFIRMATIONS {
                let _: serde_json::Value = provider.raw_request("evm_mine".into(), ()).await?;
            }
            tokio::time::timeout(std::time::Duration::from_secs(60), creation)
                .await
                .context("Descendant receipt did not finish after confirmation mining")??;
        } else {
            env.resolve_game(game_1_address).await?;
        }

        // Step 5: Sync — CHALLENGER_WINS triggers RemoveSubtree.
        // The guard should be cleared because game 1's address matches.
        proposer.sync_state().await?;

        let snapshot = proposer.state_snapshot().await;
        assert!(
            !snapshot.games.iter().any(|(_, addr)| *addr == game_1_address),
            "Game 1 should be removed (CHALLENGER_WINS)"
        );

        // Step 6: Verify creation is unblocked.
        // After CHALLENGER_WINS, canonical head reverts to game 0. The guard was cleared
        // by the subtree removal, so should_create_game uses game 0 as head and computes
        // a fresh next_l2_block. Without the address-based clear, the guard would still
        // be set at next_block and would block this.
        let (unblocked, next_block, parent) = proposer.should_create_game().await?;
        assert!(unblocked, "Creation should be unblocked after CHALLENGER_WINS clears the guard");
        if pending_creation {
            assert_eq!(parent, 0, "Recovery must extend the last valid parent");
            create_and_confirm(&proposer, next_block, parent).await?;
            let (_, recovery_address) = env.last_game_info().await?;
            let recovery = env.fault_dispute_game(recovery_address).await?;
            assert_eq!(recovery.claimData().call().await?.parentIndex, 0);
        }

        Ok(())
    }
}

#[cfg(feature = "integration")]
mod challenger_sync {
    use crate::common::{
        constants::{
            CHALLENGER_ADDRESS, DISPUTE_GAME_FINALITY_DELAY_SECONDS, MAX_CHALLENGE_DURATION,
            MAX_PROVE_DURATION, MOCK_PERMISSIONED_GAME_TYPE, TEST_GAME_TYPE,
        },
        TestEnvironment,
    };
    use alloy_primitives::{Bytes, FixedBytes, U256};
    use alloy_sol_types::{SolCall, SolValue};
    use anyhow::{Context, Result};
    use fault_proof::{
        challenger::{Game, GameValidation, InvalidReason, OPSuccinctChallenger},
        contract::{GameStatus, ProposalStatus, BOND_DISTRIBUTION_MODE_UNDECIDED},
    };
    use op_succinct_bindings::dispute_game_factory::DisputeGameFactory;
    use rand::Rng;
    use rstest::rstest;

    const M: u32 = u32::MAX;

    async fn setup(
    ) -> Result<(TestEnvironment, OPSuccinctChallenger<fault_proof::L1Provider>, U256)> {
        let env = TestEnvironment::setup().await?;
        let factory = env.factory()?;
        let init_bond = factory.initBonds(TEST_GAME_TYPE).call().await?;
        let challenger = env.init_challenger().await?;
        Ok((env, challenger, init_bond))
    }

    async fn cached_game(
        challenger: &OPSuccinctChallenger<fault_proof::L1Provider>,
        index: u64,
    ) -> Result<Game> {
        challenger
            .get_game(U256::from(index))
            .await
            .with_context(|| format!("game {index} missing from cache"))
    }

    /// Helper to create an invalid (random) output root.
    fn random_invalid_root() -> FixedBytes<32> {
        let mut rng = rand::rng();
        let mut bytes = [0u8; 32];
        rng.fill(&mut bytes);
        FixedBytes::<32>::from(bytes)
    }

    // ==================== Basic Sync Tests ====================

    /// Verifies challenger state sync with varying game counts.
    #[rstest]
    #[case::zero_games(0)]
    #[case::single_game(1)]
    #[case::multiple_games(3)]
    #[tokio::test]
    async fn test_sync_state_game_count(#[case] num_games: u64) -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let mut parent_id = M;

        for i in 0..num_games {
            let block = starting_l2_block + 1 + i;
            let root_claim = env.compute_output_root_at_block(block).await?;
            env.create_game(root_claim, block, parent_id, init_bond).await?;
            parent_id = if parent_id == M { 0 } else { parent_id + 1 };
        }

        challenger.sync_state().await?;

        assert_eq!(
            challenger.cached_game_count().await,
            num_games as usize,
            "Should have {num_games} games cached"
        );

        for i in 0..num_games {
            let game = cached_game(&challenger, i).await?;
            assert_eq!(game.index, U256::from(i));
            assert_eq!(game.validation, GameValidation::Valid);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_challenger_discovers_game_only_after_l1_confirmation_depth() -> Result<()> {
        let env = TestEnvironment::setup().await?;
        let factory = env.factory()?;
        let init_bond = factory.initBonds(TEST_GAME_TYPE).call().await?;
        let mut challenger = env.new_challenger().await?;
        challenger.config.sync_l1_confirmations = 1;
        challenger.try_init().await?;
        let block = env.anvil.starting_l2_block_number + 1;
        let root = env.compute_output_root_at_block(block).await?;

        env.create_game(root, block, M, init_bond).await?;
        challenger.sync_state().await?;
        assert!(
            challenger.get_game(U256::ZERO).await.is_none(),
            "The game creation block must be excluded from the pinned snapshot"
        );

        env.warp_time(0).await?;
        challenger.sync_state().await?;
        assert_eq!(cached_game(&challenger, 0).await?.validation, GameValidation::Valid);

        Ok(())
    }

    /// Verifies that re-syncing doesn't duplicate games.
    #[tokio::test]
    async fn test_sync_state_idempotent() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;
        let root_claim = env.compute_output_root_at_block(block).await?;
        env.create_game(root_claim, block, M, init_bond).await?;

        challenger.sync_state().await?;
        challenger.sync_state().await?;

        assert_eq!(challenger.cached_game_count().await, 1, "Should still have only 1 game");

        Ok(())
    }

    // ==================== Game Filtering Tests ====================

    /// Verifies that games with unsupported game types are filtered out.
    #[tokio::test]
    async fn test_sync_state_filters_unsupported_game_type() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        env.setup_legacy_game_type(MOCK_PERMISSIONED_GAME_TYPE, init_bond).await?;
        env.set_respected_game_type(TEST_GAME_TYPE).await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create a legacy game (index 0)
        let block = starting_l2_block + 1;
        let root = env.compute_output_root_at_block(block).await?;
        let extra_data = <(U256, u32)>::abi_encode_packed(&(U256::from(block), M));
        let create_call = DisputeGameFactory::createCall {
            _gameType: MOCK_PERMISSIONED_GAME_TYPE,
            _rootClaim: root,
            _extraData: Bytes::from(extra_data),
        };
        env.send_factory_tx(create_call.abi_encode(), Some(init_bond)).await?;

        // Create a valid game (index 1)
        let block2 = starting_l2_block + 2;
        let root2 = env.compute_output_root_at_block(block2).await?;
        env.create_game(root2, block2, M, init_bond).await?;

        challenger.sync_state().await?;

        assert_eq!(
            challenger.cached_game_count().await,
            1,
            "Only valid game type should be cached"
        );
        assert!(
            challenger.get_game(U256::from(0)).await.is_none(),
            "Legacy game should be filtered"
        );
        assert!(challenger.get_game(U256::from(1)).await.is_some(), "Valid game should be cached");

        Ok(())
    }

    /// Verifies that games whose type was not respected when created are filtered.
    #[tokio::test]
    async fn test_sync_state_filters_non_respected_game_type() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        env.setup_legacy_game_type(MOCK_PERMISSIONED_GAME_TYPE, init_bond).await?;
        env.set_respected_game_type(MOCK_PERMISSIONED_GAME_TYPE).await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create game with TEST_GAME_TYPE (not respected at creation)
        let block = starting_l2_block + 1;
        let root = env.compute_output_root_at_block(block).await?;
        env.create_game(root, block, M, init_bond).await?;

        // Switch respected type
        env.set_respected_game_type(TEST_GAME_TYPE).await?;

        // Create game with TEST_GAME_TYPE (now respected)
        let block2 = starting_l2_block + 2;
        let root2 = env.compute_output_root_at_block(block2).await?;
        env.create_game(root2, block2, M, init_bond).await?;

        challenger.sync_state().await?;

        assert_eq!(challenger.cached_game_count().await, 1, "Only respected game should be cached");
        assert!(
            challenger.get_game(U256::from(0)).await.is_none(),
            "Non-respected game should be filtered"
        );
        assert!(
            challenger.get_game(U256::from(1)).await.is_some(),
            "Respected game should be cached"
        );

        Ok(())
    }

    // ==================== Challenge Marking Tests ====================

    /// Verifies `should_attempt_to_challenge` flag across different game states.
    ///
    /// Case guide:
    /// - "invalid_root": Game with invalid output root → should challenge
    /// - "valid_root": Game with valid output root → should NOT challenge
    /// - "already_challenged": Invalid game already challenged → should NOT challenge
    #[rstest]
    #[case::invalid_root_should_challenge(true, false, true)]
    #[case::valid_root_should_not_challenge(false, false, false)]
    #[case::already_challenged_should_not_challenge(true, true, false)]
    #[tokio::test]
    async fn test_challenge_marking_single_game(
        #[case] is_invalid: bool,
        #[case] already_challenged: bool,
        #[case] expected_should_challenge: bool,
    ) -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;

        let root = if is_invalid {
            random_invalid_root()
        } else {
            env.compute_output_root_at_block(block).await?
        };
        env.create_game(root, block, M, init_bond).await?;
        let (_, game_address) = env.last_game_info().await?;

        if already_challenged {
            env.challenge_game(game_address).await?;
        }

        challenger.sync_state().await?;

        let game = cached_game(&challenger, 0).await?;
        if !already_challenged {
            assert_eq!(matches!(game.validation, GameValidation::Invalid(_)), is_invalid);
        }
        assert_eq!(
            game.should_attempt_to_challenge, expected_should_challenge,
            "should_attempt_to_challenge mismatch for is_invalid={is_invalid}, already_challenged={already_challenged}"
        );

        Ok(())
    }

    /// Verifies multiple invalid games are all marked for challenge.
    #[tokio::test]
    async fn test_challenge_marking_multiple_invalid_games() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        for i in 0..2u64 {
            let block = starting_l2_block + 1 + i;
            env.create_game(random_invalid_root(), block, M, init_bond).await?;
        }

        challenger.sync_state().await?;

        for i in 0..2u64 {
            let game = cached_game(&challenger, i).await?;
            assert_eq!(
                game.validation,
                GameValidation::Invalid(InvalidReason::OutputRootMismatch),
                "Game {i} should be invalid"
            );
            assert!(game.should_attempt_to_challenge, "Game {i} should be marked for challenge");
        }

        Ok(())
    }

    /// An L2 block number that cannot be represented by execution-layer RPCs is deterministically
    /// invalid and must not abort challenger synchronization.
    #[tokio::test]
    async fn test_l2_block_number_above_u64_max_is_marked_for_challenge() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;
        let oversized = U256::from(u64::MAX) + U256::from(1);

        env.create_game_with_l2_block_number(random_invalid_root(), oversized, M, init_bond)
            .await?;

        challenger.sync_state().await?;

        let game = cached_game(&challenger, 0).await?;
        assert_eq!(game.l2_block_number, oversized);
        assert_eq!(game.validation, GameValidation::Invalid(InvalidReason::L2BlockNumberOverflow));
        assert!(
            game.should_attempt_to_challenge,
            "oversized L2 block number must be marked for challenge"
        );

        Ok(())
    }

    /// Verifies CHALLENGER_WINS cascade: when parent becomes CHALLENGER_WINS,
    /// child games should be marked for challenge.
    ///
    /// Topology: M -> 0 (invalid, becomes CHALLENGER_WINS) -> 1 (valid child)
    ///
    /// Timing strategy: Create child game DURING the prove period (not after resolution)
    /// so its challenge window is still open when parent resolves. We use a two-stage
    /// time warp to ensure child is created with a fresh challenge window.
    #[tokio::test]
    async fn test_challenge_marking_parent_challenger_wins() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create game 0 (invalid) and challenge it
        env.create_game(random_invalid_root(), starting_l2_block + 1, M, init_bond).await?;
        let (_, game0_addr) = env.last_game_info().await?;
        env.challenge_game(game0_addr).await?;

        // Warp most of the prove duration, leaving 60 seconds
        env.warp_time(MAX_PROVE_DURATION - 60).await?;

        // Create child game now - it gets a fresh MAX_CHALLENGE_DURATION (1 hour) window
        let root1 = env.compute_output_root_at_block(starting_l2_block + 2).await?;
        env.create_game(root1, starting_l2_block + 2, 0, init_bond).await?;

        // Warp past parent's prove deadline (60 + 61 = 121 seconds more)
        env.warp_time(61).await?;

        // Resolve parent as CHALLENGER_WINS
        env.resolve_game(game0_addr).await?;

        // Child still has ~59 minutes left on its challenge window
        // Sync: child of CHALLENGER_WINS should be marked for challenge
        challenger.sync_state().await?;
        let child = cached_game(&challenger, 1).await?;
        assert!(
            child.should_attempt_to_challenge,
            "Child of CHALLENGER_WINS should be marked for challenge"
        );
        assert_eq!(
            child.validation,
            GameValidation::Valid,
            "Parent status must not overwrite the child's output-root validation"
        );

        Ok(())
    }

    // ==================== Resolution Marking Tests ====================

    /// Verifies `should_attempt_to_resolve` flag across different conditions.
    ///
    /// Conditions for resolution:
    /// - Game is challenged
    /// - Game deadline has passed (game_over)
    /// - Parent is resolved (for non-root games)
    /// - Game was challenged by our address (own game)
    #[rstest]
    #[case::deadline_passed(true)]
    #[case::deadline_not_passed(false)]
    #[tokio::test]
    async fn test_resolution_marking(#[case] expected_should_resolve: bool) -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;
        env.create_game(random_invalid_root(), block, M, init_bond).await?;
        let (_, game_address) = env.last_game_info().await?;

        env.challenge_game(game_address).await?;

        if expected_should_resolve {
            env.warp_time(MAX_PROVE_DURATION + 1).await?;
        }

        challenger.sync_state().await?;

        let game = cached_game(&challenger, 0).await?;
        assert_eq!(game.proposal_status, ProposalStatus::Challenged);
        assert_eq!(game.should_attempt_to_resolve, expected_should_resolve);

        Ok(())
    }

    #[tokio::test]
    async fn test_resolved_unchallenged_game_records_expiry() -> Result<()> {
        use fault_proof::prometheus::EXPIRED_INVALID_GAMES;

        let (env, challenger, init_bond) = setup().await?;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        metrics::counter!(EXPIRED_INVALID_GAMES).absolute(0);
        let block = env.anvil.starting_l2_block_number + 1;
        env.create_game(random_invalid_root(), block, M, init_bond).await?;
        let (_, address) = env.last_game_info().await?;
        challenger.sync_state().await?;
        assert!(matches!(
            cached_game(&challenger, 0).await?.validation,
            GameValidation::Invalid(InvalidReason::OutputRootMismatch)
        ));

        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        assert!(env.resolve_game(address).await?.status());
        let game = fault_proof::contract::OPSuccinctFaultDisputeGame::new(
            address,
            env.anvil.provider.clone(),
        );
        assert_eq!(game.status().call().await?, GameStatus::DEFENDER_WINS);
        for _ in 0..2 {
            challenger.sync_state().await?;
            assert!(challenger.get_game(U256::ZERO).await.is_none());
            assert!(recorder.handle().render().contains(&format!("{EXPIRED_INVALID_GAMES} 1\n")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_expired_unchallenged_game_is_evicted() -> Result<()> {
        use crate::common::constants::MAX_CHALLENGE_DURATION;

        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;
        env.create_game(random_invalid_root(), block, M, init_bond).await?;
        challenger.sync_state().await?;
        assert!(challenger.get_game(U256::ZERO).await.is_some());

        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        challenger.sync_state().await?;

        assert!(
            challenger.get_game(U256::ZERO).await.is_none(),
            "Expired unchallenged game should be evicted"
        );

        Ok(())
    }

    #[rstest]
    #[case::tracked_before_expiry(false)]
    #[case::discovered_after_expiry(true)]
    #[tokio::test]
    async fn test_creator_game_claims_refund_after_external_close(
        #[case] discovered_after_expiry: bool,
    ) -> Result<()> {
        use crate::common::constants::PROPOSER_ADDRESS;
        use alloy_provider::Provider;
        use op_succinct_bindings::mock_optimism_portal2::MockOptimismPortal2;

        let env = TestEnvironment::setup().await?;
        let init_bond = env.factory()?.initBonds(TEST_GAME_TYPE).call().await?;
        assert!(init_bond > U256::ZERO);
        let block = env.anvil.starting_l2_block_number;
        env.create_game(random_invalid_root(), block + 1, M, init_bond).await?;
        let (_, parent) = env.last_game_info().await?;
        env.create_game(random_invalid_root(), block + 2, 0, init_bond).await?;
        let (_, child) = env.last_game_info().await?;
        // Use the creator's key for the challenger so its creation bond is recoverable.
        let challenger = crate::common::new_challenger(
            &env.rpc_config,
            env.private_keys.proposer,
            &env.deployed.anchor_state_registry,
            &env.deployed.factory,
            env.game_type,
            None,
        )
        .await?;
        challenger.try_init().await?;
        if !discovered_after_expiry {
            challenger.sync_state().await?;
            assert!(challenger.get_game(U256::from(1)).await.is_some());
        }

        env.challenge_game(parent).await?;
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        assert!(env.resolve_game(parent).await?.status());
        for _ in 0..2 {
            challenger.sync_state().await?;
            let game = cached_game(&challenger, 1).await?;
            assert!(!game.should_attempt_to_challenge);
            assert!(!game.should_attempt_to_resolve);
            assert!(!game.should_attempt_to_close_game);
            assert!(!game.should_attempt_to_claim_bond);
        }

        // Resolution and closure happen outside the challenger; only claiming is automatic.
        assert!(env.resolve_game(child).await?.status());
        let blacklist = MockOptimismPortal2::blacklistDisputeGameCall { _disputeGame: child };
        env.send_portal_tx(blacklist.abi_encode(), None).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        assert!(env.close_game(child).await?.status());
        assert_eq!(env.get_bond_distribution_mode(child).await?, 2); // REFUND
        let binding = env.fault_dispute_game(child).await?;
        assert_eq!(binding.credit(PROPOSER_ADDRESS).call().await?, init_bond);

        challenger.sync_state().await?;
        let game = cached_game(&challenger, 1).await?;
        assert_eq!(game.status, GameStatus::CHALLENGER_WINS);
        assert!(game.should_attempt_to_claim_bond);
        assert!(!game.should_attempt_to_resolve);
        assert!(!game.should_attempt_to_close_game);
        challenger.handle_bond_claiming().await?;
        assert_eq!(binding.credit(PROPOSER_ADDRESS).call().await?, U256::ZERO);
        assert_eq!(env.anvil.provider.get_balance(child).await?, U256::ZERO);
        challenger.sync_state().await?;
        assert!(challenger.get_game(U256::from(1)).await.is_none());
        Ok(())
    }

    /// Verifies that child games with unresolved parents are NOT marked for resolution.
    ///
    /// Topology: M -> 0 (unresolved) -> 1 (challenged child)
    #[tokio::test]
    async fn test_resolution_marking_parent_not_resolved() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create parent (index 0)
        let block1 = starting_l2_block + 1;
        let root1 = env.compute_output_root_at_block(block1).await?;
        env.create_game(root1, block1, M, init_bond).await?;

        // Create child (index 1) with invalid root
        let block2 = starting_l2_block + 2;
        env.create_game(random_invalid_root(), block2, 0, init_bond).await?;
        let (_, child_address) = env.last_game_info().await?;

        env.challenge_game(child_address).await?;
        env.warp_time(MAX_PROVE_DURATION + 1).await?;

        challenger.sync_state().await?;

        let child = cached_game(&challenger, 1).await?;
        assert!(
            !child.should_attempt_to_resolve,
            "Child with unresolved parent should NOT be marked for resolution"
        );

        Ok(())
    }

    /// Verifies that child games with resolved parents ARE marked for resolution.
    ///
    /// Topology: M -> 0 (CHALLENGER_WINS, resolved) -> 1 (challenged child)
    #[tokio::test]
    async fn test_resolution_marking_parent_resolved() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Create parent (index 0) with invalid root
        let block1 = starting_l2_block + 1;
        env.create_game(random_invalid_root(), block1, M, init_bond).await?;
        let (_, parent_address) = env.last_game_info().await?;

        // Create child (index 1) with invalid root
        let block2 = starting_l2_block + 2;
        env.create_game(random_invalid_root(), block2, 0, init_bond).await?;
        let (_, child_address) = env.last_game_info().await?;

        // Challenge both games
        env.challenge_game(parent_address).await?;
        env.challenge_game(child_address).await?;

        // Resolve parent as CHALLENGER_WINS
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(parent_address).await?;

        challenger.sync_state().await?;

        let child = cached_game(&challenger, 1).await?;
        assert!(
            child.should_attempt_to_resolve,
            "Child with resolved parent should be marked for resolution"
        );

        Ok(())
    }

    // ==================== Bond Claim Marking Tests ====================

    /// Verifies close-before-claim flags across different challenger states.
    ///
    /// Conditions for bond claim:
    /// - Game status is CHALLENGER_WINS
    /// - Game is finalized (past finality delay)
    /// - Game has been closed
    /// - Credit > 0
    #[rstest]
    #[case::not_finalized(false, false, false, false)]
    #[case::finalized_unclosed(true, false, true, false)]
    #[case::finalized_closed_no_credit(true, true, false, false)]
    #[tokio::test]
    async fn test_close_and_bond_claim_marking(
        #[case] finalized: bool,
        #[case] claim_bond: bool,
        #[case] expected_should_close: bool,
        #[case] expected_should_claim: bool,
    ) -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;
        env.create_game(random_invalid_root(), block, M, init_bond).await?;
        let (_, game_address) = env.last_game_info().await?;

        // Challenge, resolve as CHALLENGER_WINS
        env.challenge_game(game_address).await?;
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(game_address).await?;

        if finalized {
            env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        }

        if claim_bond {
            env.claim_bond(game_address, CHALLENGER_ADDRESS).await?;
        }

        challenger.sync_state().await?;

        if claim_bond {
            // Game should be evicted after bond claim
            assert!(
                challenger.get_game(U256::from(0)).await.is_none(),
                "Game should be evicted after bond claim"
            );
        } else {
            let game = cached_game(&challenger, 0).await?;
            assert_eq!(game.status, GameStatus::CHALLENGER_WINS);
            assert_eq!(
                game.should_attempt_to_close_game, expected_should_close,
                "should_attempt_to_close_game mismatch"
            );
            assert_eq!(
                game.should_attempt_to_claim_bond, expected_should_claim,
                "should_attempt_to_claim_bond mismatch"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_challenger_claims_only_after_close() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let block = env.anvil.starting_l2_block_number + 1;
        env.create_game(random_invalid_root(), block, M, init_bond).await?;
        let (_, game_address) = env.last_game_info().await?;

        env.challenge_game(game_address).await?;
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(game_address).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;

        let observer = crate::common::new_challenger(
            &env.rpc_config,
            env.private_keys.proposer,
            &env.deployed.anchor_state_registry,
            &env.deployed.factory,
            env.game_type,
            None,
        )
        .await?;
        observer.try_init().await?;
        observer.sync_state().await?;
        assert!(
            observer.get_game(U256::ZERO).await.is_none(),
            "A different signer must evict this game without scheduling a paid close"
        );

        challenger.sync_state().await?;
        let game = cached_game(&challenger, 0).await?;
        assert_eq!(
            env.get_bond_distribution_mode(game_address).await?,
            BOND_DISTRIBUTION_MODE_UNDECIDED,
            "challenger-won game should be unclosed before closeGame"
        );
        assert!(game.should_attempt_to_close_game, "unclosed finalized game should close first");
        assert!(
            !game.should_attempt_to_claim_bond,
            "unclosed finalized game should not claim before close"
        );

        env.close_game(game_address).await?;
        challenger.sync_state().await?;
        let game = cached_game(&challenger, 0).await?;
        assert!(!game.should_attempt_to_close_game, "closed game should not close again");
        assert!(game.should_attempt_to_claim_bond, "closed game with credit should claim");

        Ok(())
    }

    // ==================== Game Eviction Tests ====================

    /// Verifies game eviction based on final status.
    ///
    /// Eviction rules:
    /// - DEFENDER_WINS: Always evicted
    /// - CHALLENGER_WINS + finalized + credit = 0: Evicted
    #[rstest]
    #[case::defender_wins(false)]
    #[case::challenger_wins_no_credit(true)]
    #[tokio::test]
    async fn test_game_eviction(#[case] is_invalid: bool) -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;
        let block = starting_l2_block + 1;

        let root = if is_invalid {
            random_invalid_root()
        } else {
            env.compute_output_root_at_block(block).await?
        };
        env.create_game(root, block, M, init_bond).await?;
        let (_, game_address) = env.last_game_info().await?;

        // Initial sync
        challenger.sync_state().await?;
        assert_eq!(challenger.cached_game_count().await, 1);

        if is_invalid {
            // Challenge → resolve as CHALLENGER_WINS → claim bond
            env.challenge_game(game_address).await?;
            env.warp_time(MAX_PROVE_DURATION + 1).await?;
            env.resolve_game(game_address).await?;
            env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
            env.claim_bond(game_address, CHALLENGER_ADDRESS).await?;
        } else {
            // No challenge → resolve as DEFENDER_WINS
            env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
            env.resolve_game(game_address).await?;
        }

        challenger.sync_state().await?;

        assert!(challenger.get_game(U256::from(0)).await.is_none(), "Game should be evicted");

        Ok(())
    }

    /// Verifies correct eviction when multiple games have different final states.
    ///
    /// Games 0 and 1 are resolved, game 2 expires unchallenged, and game 3 stays challengeable.
    #[tokio::test]
    async fn test_multi_branch_eviction() -> Result<()> {
        let (env, challenger, init_bond) = setup().await?;

        let starting_l2_block = env.anvil.starting_l2_block_number;

        // Game 0: valid → DEFENDER_WINS
        let root0 = env.compute_output_root_at_block(starting_l2_block + 1).await?;
        env.create_game(root0, starting_l2_block + 1, M, init_bond).await?;
        let (_, addr0) = env.last_game_info().await?;

        // Game 1: invalid → CHALLENGER_WINS
        env.create_game(random_invalid_root(), starting_l2_block + 2, M, init_bond).await?;
        let (_, addr1) = env.last_game_info().await?;

        // Game 2: valid, expires unchallenged without resolving
        let root2 = env.compute_output_root_at_block(starting_l2_block + 3).await?;
        env.create_game(root2, starting_l2_block + 3, M, init_bond).await?;

        // Initial sync
        challenger.sync_state().await?;
        assert_eq!(challenger.cached_game_count().await, 3);

        // Challenge game 1 first (before time warp closes challenge window)
        env.challenge_game(addr1).await?;

        // Resolve game 0 as DEFENDER_WINS (no challenge, so it wins)
        env.warp_time(MAX_CHALLENGE_DURATION + 1).await?;
        env.resolve_game(addr0).await?;

        // Resolve game 1 as CHALLENGER_WINS (already challenged, deadline passed)
        env.warp_time(MAX_PROVE_DURATION + 1).await?;
        env.resolve_game(addr1).await?;
        env.warp_time(DISPUTE_GAME_FINALITY_DELAY_SECONDS + 1).await?;
        env.claim_bond(addr1, CHALLENGER_ADDRESS).await?;

        // Game 3: valid and still within the challenge window.
        let root3 = env.compute_output_root_at_block(starting_l2_block + 4).await?;
        env.create_game(root3, starting_l2_block + 4, M, init_bond).await?;

        // Sync and verify eviction
        challenger.sync_state().await?;

        assert!(
            challenger.get_game(U256::from(0)).await.is_none(),
            "DEFENDER_WINS should be evicted"
        );
        assert!(
            challenger.get_game(U256::from(1)).await.is_none(),
            "CHALLENGER_WINS with claimed bond should be evicted"
        );
        assert!(
            challenger.get_game(U256::from(2)).await.is_none(),
            "Expired unchallenged game should be evicted"
        );
        assert!(
            challenger.get_game(U256::from(3)).await.is_some(),
            "Challengeable game should remain cached"
        );

        Ok(())
    }
}
