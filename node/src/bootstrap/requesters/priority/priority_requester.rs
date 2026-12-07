use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use rsnano_ledger::Ledger;
use rsnano_network::Channel;
use rsnano_nullable_clock::{SteadyClock, Timestamp};
use rsnano_stats::{StatsCollection, StatsSource};

use super::{
    pull_count_decider::PullCountDecider,
    query_factory::QueryFactory,
};
use crate::{
    block_processing::{BlockProcessorQueue, BlockSource},
    bootstrap::{
        AscPullQuerySpec, BootstrapConfig, BootstrapPromise, PollResult,
        requesters::channel_waiter::{ChannelWaiter, ChannelWaiterStats},
        state::BootstrapState,
    },
};

pub(crate) struct PriorityRequester {
    state: PriorityState,
    block_processor_queue: Arc<BlockProcessorQueue>,
    channel_waiter: ChannelWaiter,
    pub block_processor_threshold: usize,
    query_factory: QueryFactory,
    #[allow(dead_code)]
    clock: Arc<SteadyClock>,
    stats: Arc<PriorityRequesterStats>,
}

impl PriorityRequester {
    pub(crate) fn new(
        block_processor_queue: Arc<BlockProcessorQueue>,
        channel_waiter: ChannelWaiter,
        clock: Arc<SteadyClock>,
        ledger: Arc<Ledger>,
        config: &BootstrapConfig,
    ) -> Self {
        let pull_type_decider = crate::bootstrap::state::candidate_accounts::PullTypeDecider::new(config.optimistic_request_percentage);
        let pull_count_decider = PullCountDecider::new(config.max_pull_count);
        let query_factory = QueryFactory::new(ledger, pull_type_decider, pull_count_decider);
        let stats = Arc::new(PriorityRequesterStats {
            channel_waiter: channel_waiter.stats(),
            ..Default::default()
        });

        Self {
            state: PriorityState::Initial,
            block_processor_queue,
            stats,
            channel_waiter,
            query_factory,
            block_processor_threshold: 16384,
            clock,
        }
    }

    pub fn stats(&self) -> Arc<PriorityRequesterStats> {
        self.stats.clone()
    }

    fn block_processor_free(&self) -> bool {
        self.block_processor_queue.queue_len(BlockSource::Bootstrap)
            < self.block_processor_threshold
    }

    pub(crate) fn poll_step(
        &mut self,
        state_mutex: &Arc<Mutex<BootstrapState>>,
        now: Timestamp,
    ) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                PriorityState::Initial => {
                    self.stats.loop_count.fetch_add(1, Ordering::Relaxed);
                    self.state = PriorityState::WaitBlockProcessor;
                }
                PriorityState::WaitBlockProcessor => {
                    if self.block_processor_free() {
                        self.state = PriorityState::WaitChannel;
                    } else {
                        self.stats
                            .wait_block_processor
                            .fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                PriorityState::WaitChannel => {
                    match self.channel_waiter.poll_unlocked(state_mutex, now) {
                        PollResult::Progress => {}
                        PollResult::Wait => return PollResult::Wait,
                        PollResult::Finished(channel) => {
                            self.state = PriorityState::WaitPriority(channel);
                        }
                    }
                }
                PriorityState::WaitPriority(ref channel) => {
                    #[allow(unused_mut)]
                    let mut next = {
                        let mut state = state_mutex.lock();
                        let next = state.next_priority(now);
                        if next.account.is_zero() {
                            state.scoring.request_finished(channel.channel_id());
                        }
                        next
                    };

                    if next.account.is_zero() {
                        self.stats.wait_priority.fetch_add(1, Ordering::Relaxed);
                        self.state = PriorityState::Initial;
                        return PollResult::Wait;
                    }

                    #[cfg(not(test))]
                    if next.target_hash.is_zero() {
                        let dep_opt = state_mutex
                            .lock()
                            .candidate_accounts
                            .next_dependency_for_account(&next.account);
                        if let Some(dep_hash) = dep_opt {
                            if self.query_factory.block_exists(&dep_hash) {
                                let mut state = state_mutex.lock();
                                state.candidate_accounts.unblock_hash(&dep_hash);
                                if state
                                    .candidate_accounts
                                    .count_by_dependency_account(&next.account)
                                    > 0
                                {
                                    state.candidate_accounts.reset_last_request(&next.account);
                                    state.candidate_accounts.priority_set_safe(&next.account);
                                } else {
                                    state.candidate_accounts.priority_erase(&next.account);
                                }
                                state.scoring.request_finished(channel.channel_id());
                                self.state = PriorityState::Initial;
                                continue;
                            } else if next.fails > 0 {
                                next.target_hash = dep_hash;
                            }
                        }
                    }

                    #[cfg(not(test))]
                    if !next.target_hash.is_zero() {
                        if self.query_factory.block_exists(&next.target_hash) {
                            let is_fulfilled_dep = {
                                let mut state = state_mutex.lock();
                                if state.candidate_accounts.has_dependency(&next.target_hash) {
                                    state.candidate_accounts.clear_gap_target(&next.account);
                                    state.candidate_accounts.unblock_hash(&next.target_hash);
                                    if state
                                        .candidate_accounts
                                        .count_by_dependency_account(&next.account)
                                        > 0
                                    {
                                        state.candidate_accounts.reset_last_request(&next.account);
                                        state.candidate_accounts.priority_set_safe(&next.account);
                                    } else {
                                        state.candidate_accounts.priority_erase(&next.account);
                                    }
                                    state.scoring.request_finished(channel.channel_id());
                                    true
                                } else {
                                    false
                                }
                            };
                            if is_fulfilled_dep {
                                self.state = PriorityState::Initial;
                                continue;
                            }
                        }
                        let query = self
                            .query_factory
                            .create_target_hash_query(&next, channel.clone());
                        self.state = PriorityState::Initial;
                        return PollResult::Finished(query);
                    }

                    // Query account head/confirmed frontier with NO BootstrapState lock held!
                    // Start optimistically from `head` on the first pull (`fails == 0`) even for
                    // `PullType::Safe` accounts so unconfirmed/pruned chains on disk are not
                    // re-downloaded from height 1 or lagging `confirmed_frontier`. If pulling from
                    // `head` fails or returns `NothingNew` (`fails > 0`), escalate to `PullType::Safe`
                    // to heal forks or internal chain breaks.
                    let heal = next.fails > 0;
                    let pull_type = if next.pull_type == crate::bootstrap::state::PullType::Safe
                        && heal
                    {
                        crate::bootstrap::state::PullType::Safe
                    } else {
                        self.query_factory.pull_type_decider.decide_pull_type()
                    };
                    let (head, confirmed_frontier) = match pull_type {
                        crate::bootstrap::state::PullType::Optimistic => (
                            self.query_factory.get_account_head(&next.account, heal),
                            rsnano_core::BlockHash::zero(),
                        ),
                        crate::bootstrap::state::PullType::Safe => self
                            .query_factory
                            .get_account_info_for_pull(&next.account, heal),
                    };
                    let query = self.query_factory.create_priority_query(
                        &next,
                        channel.clone(),
                        pull_type,
                        head,
                        confirmed_frontier,
                    );

                    self.state = PriorityState::Initial;
                    return PollResult::Finished(query);
                }
            }
        }
    }
}

enum PriorityState {
    Initial,
    WaitBlockProcessor,
    WaitChannel,
    WaitPriority(Arc<Channel>),
}

impl BootstrapPromise<AscPullQuerySpec> for PriorityRequester {
    fn poll(&mut self, state: &mut BootstrapState, now: Timestamp) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                PriorityState::Initial => {
                    self.stats.loop_count.fetch_add(1, Ordering::Relaxed);
                    self.state = PriorityState::WaitBlockProcessor;
                }
                PriorityState::WaitBlockProcessor => {
                    if self.block_processor_free() {
                        self.state = PriorityState::WaitChannel;
                    } else {
                        self.stats
                            .wait_block_processor
                            .fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                PriorityState::WaitChannel => match self.channel_waiter.poll(state, now) {
                    PollResult::Progress => {}
                    PollResult::Wait => return PollResult::Wait,
                    PollResult::Finished(channel) => {
                        self.state = PriorityState::WaitPriority(channel);
                    }
                },
                PriorityState::WaitPriority(ref channel) => {
                    if let Some(query) =
                        self.query_factory
                            .next_priority_query(state, channel.clone(), self.clock.now())
                    {
                        self.state = PriorityState::Initial;
                        return PollResult::Finished(query);
                    } else {
                        self.stats.wait_priority.fetch_add(1, Ordering::Relaxed);
                        state.scoring.request_finished(channel.channel_id());
                        self.state = PriorityState::Initial;
                        return PollResult::Wait;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct PriorityRequesterStats {
    pub loop_count: AtomicU64,
    pub wait_block_processor: AtomicU64,
    pub wait_priority: AtomicU64,
    pub channel_waiter: Arc<ChannelWaiterStats>,
}

impl StatsSource for PriorityRequesterStats {
    fn collect_stats(&self, result: &mut StatsCollection) {
        const STAT_NAME: &'static str = "boot_requester_prio";

        result.insert(STAT_NAME, "loop", self.loop_count.load(Ordering::Relaxed));
        result.insert(
            STAT_NAME,
            "wait_block_processor",
            self.wait_block_processor.load(Ordering::Relaxed),
        );
        result.insert(
            STAT_NAME,
            "wait_block_processor",
            self.wait_block_processor.load(Ordering::Relaxed),
        );
        result.insert(
            STAT_NAME,
            "wait_priority",
            self.wait_priority.load(Ordering::Relaxed),
        );

        self.channel_waiter.collect_stats(STAT_NAME, result);
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use rsnano_core::utils::FairRwLock as RwLock;
    use spin::Mutex;

    use rsnano_core::Account;
    use rsnano_ledger::Ledger;
    use rsnano_network::{Network, token_bucket::TokenBucket};
    use rsnano_nullable_clock::SteadyClock;

    use super::PriorityRequester;
    use crate::{
        block_processing::BlockProcessorQueue,
        bootstrap::{
            BootstrapConfig, PollResult, progress,
            requesters::{
                channel_waiter::ChannelWaiter, priority::priority_requester::PriorityState,
            },
            state::BootstrapState,
        },
    };

    #[test]
    fn happy_path() {
        let mut state = BootstrapState::default();
        let account = Account::from(42);
        state.candidate_accounts.priority_up(&account);

        let (mut requester, network) = create_requester();
        network.write().add_test_channel();
        let PollResult::Finished(result) = progress(&mut requester, &mut state) else {
            panic!("Finished expected");
        };

        assert_eq!(result.account, account);
    }

    #[test]
    fn wait_block_processor() {
        let mut state = BootstrapState::default();

        let (mut requester, _) = create_requester();
        requester.block_processor_threshold = 0;

        let result = progress(&mut requester, &mut state);

        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, PriorityState::WaitBlockProcessor));
    }

    #[test]
    fn wait_channel() {
        let mut state = BootstrapState::default();
        let (mut requester, _) = create_requester();

        let result = progress(&mut requester, &mut state);

        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, PriorityState::WaitChannel));
    }

    #[test]
    fn wait_priority() {
        let mut state = BootstrapState::default();
        let (mut requester, network) = create_requester();
        network.write().add_test_channel();

        let result = progress(&mut requester, &mut state);

        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, PriorityState::Initial));
        assert_eq!(
            requester
                .stats
                .wait_priority
                .load(core::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    fn create_requester() -> (PriorityRequester, Arc<RwLock<Network>>) {
        let block_processor_queue = Arc::new(BlockProcessorQueue::default());
        let network = Arc::new(RwLock::new(Network::new_test_instance()));
        let rate_limiter = Arc::new(Mutex::new(TokenBucket::new(1024)));
        let channel_waiter = ChannelWaiter::new(network.clone(), rate_limiter, 1024);
        let clock = Arc::new(SteadyClock::new_null());
        let ledger = Arc::new(Ledger::new_null());
        let config = BootstrapConfig::default();

        let requester = PriorityRequester::new(
            block_processor_queue,
            channel_waiter,
            clock,
            ledger,
            &config,
        );

        (requester, network)
    }

    #[test]
    fn safe_account_starts_from_head_then_escalates_on_failure() {
        use kernel_common::storage::{
            bpm::BufferPool, btree::BTree, StorageContext, SHARDS, SHARD_COUNT,
        };
        use rsnano_core::{AccountInfo, BlockHash, ConfirmationHeightInfo};
        use rsnano_messages::{AscPullReqType, HashType};
        use rsnano_nullable_clock::Timestamp;

        let _storage_guard = crate::wallets::TEST_STORAGE_LOCK.lock();
        let ramdisk_mb = ((SHARD_COUNT * 64 + 64) * 4096) / (1024 * 1024) + 2;
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(ramdisk_mb)));
        for i in 0..SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 64);
            *SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let b_conf = rsnano_core::SavedBlock::new_test_instance_with_key(11);
        let b_head = rsnano_core::SavedBlock::new_test_instance_with_key(22);
        let head = b_head.hash();
        let conf_frontier = b_conf.hash();
        let account = b_head.account();

        let ledger = Arc::new(Ledger::new_null());
        ledger.store.block.put(&b_conf);
        ledger.store.block.put(&b_head);
        ledger.store.account.put(
            &account,
            &AccountInfo {
                head,
                open_block: conf_frontier,
                block_count: 2,
                ..Default::default()
            },
        );
        ledger
            .store
            .confirmation_height
            .put(&account, &ConfirmationHeightInfo::new(1, conf_frontier));

        let block_processor_queue = Arc::new(BlockProcessorQueue::default());
        let network = Arc::new(RwLock::new(Network::new_test_instance()));
        network.write().add_test_channel();
        let rate_limiter = Arc::new(Mutex::new(TokenBucket::new(1024)));
        let channel_waiter = ChannelWaiter::new(network, rate_limiter, 1024);
        let clock = Arc::new(SteadyClock::new_null());
        let mut config = BootstrapConfig::default();
        config.optimistic_request_percentage = 100;

        let mut requester = PriorityRequester::new(
            block_processor_queue,
            channel_waiter,
            clock,
            ledger,
            &config,
        );

        let state = Arc::new(Mutex::new(BootstrapState::new(config)));
        state.lock().candidate_accounts.priority_set_safe(&account);

        let now = Timestamp::new_test_instance();
        let PollResult::Finished(first_spec) = requester.poll_step(&state, now) else {
            panic!("Expected first query");
        };
        match first_spec.req_type {
            AscPullReqType::Blocks(p) => {
                assert_eq!(p.start_type, HashType::Block);
                assert_eq!(BlockHash::from(p.start), head);
            }
            _ => panic!("Expected Blocks request"),
        }

        // Simulate empty/failed optimistic response (`fails` becomes 1) and re-promote to Safe.
        {
            let mut guard = state.lock();
            guard.candidate_accounts.priority_down(&account);
            guard.candidate_accounts.reset_last_request(&account);
            guard.candidate_accounts.priority_set_safe(&account);
        }

        let PollResult::Finished(retry_spec) = requester.poll_step(&state, now) else {
            panic!("Expected retry query");
        };
        match retry_spec.req_type {
            AscPullReqType::Blocks(p) => {
                assert_eq!(p.start_type, HashType::Block);
                assert_eq!(BlockHash::from(p.start), conf_frontier);
            }
            _ => panic!("Expected Blocks request"),
        }
    }
}
