use alloc::sync::Arc;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::{Mutex, MutexGuard};
use crate::utils::{JoinHandle, Condvar};
use core::time::Duration;

use tracing::warn;

use rsnano_core::{
    utils::{ContainerInfo, ContainerInfoProvider},
    Account,
};
use rsnano_ledger::{AnySet, Ledger};
use rsnano_messages::{AscPullAck, BlocksAckPayload};
use rsnano_network::{token_bucket::TokenBucket, ChannelId, DeadChannelCleanupStep, Network};
use rsnano_nullable_clock::SteadyClock;
use rsnano_stats::{DetailType, Sample, StatType, Stats, StatsCollection, StatsSource};

use super::{
    block_inspector::BlockInspector,
    cleanup::BootstrapCleanup,
    requesters::Requesters,
    response_processor::{ProcessError, ResponseProcessor},
    state::{BootstrapState, CandidateAccountsConfig},
    FrontierScanConfig,
};
use crate::{
    block_processing::{BlockProcessorQueue, ProcessedResult},
    transport::MessageSender,
};

#[derive(Clone, Debug, PartialEq)]
pub struct BootstrapConfig {
    pub enable: bool,
    pub enable_priorities: bool,
    pub enable_dependency_walker: bool,
    pub enable_frontier_scan: bool,
    /// Maximum number of un-responded requests per channel, should be lower or equal to bootstrap server max queue size
    pub channel_limit: usize,
    /// Limit of outgoing messages/s over all channels
    pub rate_limit: usize,
    pub database_rate_limit: usize,
    pub frontier_rate_limit: usize,
    pub database_warmup_ratio: usize,
    pub max_pull_count: u8,
    pub request_timeout: Duration,
    pub throttle_coefficient: usize,
    pub throttle_wait: Duration,
    pub block_processor_theshold: usize,
    /** Minimum accepted protocol version used when bootstrapping */
    pub min_protocol_version: u8,
    pub max_requests: usize,
    pub optimistic_request_percentage: u8,
    pub candidate_accounts: CandidateAccountsConfig,
    pub frontier_scan: FrontierScanConfig,
    /// How many frontier acks can get queued in the processor
    pub max_pending_frontier_responses: usize,
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        Self {
            enable: true,
            enable_priorities: true,
            enable_dependency_walker: true,
            enable_frontier_scan: true,
            channel_limit: 16,
            rate_limit: 500,
            database_rate_limit: 256,
            frontier_rate_limit: 32,
            database_warmup_ratio: 10,
            max_pull_count: BlocksAckPayload::MAX_BLOCKS,
            #[cfg(not(test))]
            request_timeout: Duration::from_secs(5),
            #[cfg(test)]
            request_timeout: Duration::from_secs(15),
            throttle_coefficient: 8 * 1024,
            throttle_wait: Duration::from_millis(100),
            block_processor_theshold: 16384,
            min_protocol_version: 0x14, // TODO don't hard code
            max_requests: 1024,
            #[cfg(not(test))]
            optimistic_request_percentage: 100,
            #[cfg(test)]
            optimistic_request_percentage: 75,
            candidate_accounts: Default::default(),
            frontier_scan: FrontierScanConfig {
                parallelism: 32,
                consideration_count: 2,
                candidates: 1000,
                cooldown: Duration::from_secs(2),
            },
            max_pending_frontier_responses: 16,
        }
    }
}

pub struct Bootstrapper {
    stats: Arc<Stats>,
    threads: Mutex<Option<Threads>>,
    state: Arc<Mutex<BootstrapState>>,
    state_changed: Arc<Condvar>,
    config: BootstrapConfig,
    clock: Arc<SteadyClock>,
    ledger: Arc<Ledger>,
    response_handler: ResponseProcessor,
    block_inspector: BlockInspector,
    requesters: Requesters,
}

struct Threads {
    cleanup: JoinHandle<()>,
}

impl Bootstrapper {
    pub fn get_state(&self) -> Arc<Mutex<BootstrapState>> {
        self.state.clone()
    }
    pub(crate) fn new(
        block_processor_queue: Arc<BlockProcessorQueue>,
        ledger: Arc<Ledger>,
        stats: Arc<Stats>,
        network: Arc<RwLock<Network>>,
        message_sender: MessageSender,
        config: BootstrapConfig,
        clock: Arc<SteadyClock>,
    ) -> Self {
        let limiter = Arc::new(Mutex::new(TokenBucket::new(config.rate_limit)));
        let state = Arc::new(Mutex::new(BootstrapState::new(config.clone())));
        let state_changed = Arc::new(Condvar::new());

        let mut response_handler = ResponseProcessor::new(
            state.clone(),
            stats.clone(),
            block_processor_queue.clone(),
            ledger.clone(),
        );
        response_handler.set_max_pending_frontiers(config.max_pending_frontier_responses);

        let block_inspector =
            BlockInspector::new(state.clone(), ledger.clone(), stats.clone(), clock.clone());

        let requesters = Requesters::new(
            limiter.clone(),
            config.clone(),
            stats.clone(),
            message_sender.clone(),
            state.clone(),
            state_changed.clone(),
            clock.clone(),
            ledger.clone(),
            block_processor_queue,
            network,
        );

        Self {
            threads: Mutex::new(None),
            state,
            state_changed,
            config,
            stats,
            clock,
            ledger,
            response_handler,
            block_inspector,
            requesters,
        }
    }

    pub fn new_null() -> Self {
        let block_processor_queue = Arc::new(BlockProcessorQueue::default());
        let ledger = Arc::new(Ledger::new_null());
        let stats = Arc::new(Stats::default());
        let network = Arc::new(RwLock::new(Network::new_test_instance()));
        let message_sender = MessageSender::new_null();
        let config = BootstrapConfig::default();
        let clock = Arc::new(SteadyClock::new_null());

        Self::new(
            block_processor_queue,
            ledger,
            stats,
            network,
            message_sender,
            config,
            clock,
        )
    }

    pub fn initialize(&self, genesis_account: &Account) {
        self.prioritize_account(genesis_account);
    }

    /// Feeds routing hints from a signature-verified peer telemetry into bootstrap peer scoring.
    /// Pruned peers (`TelemetryMaker::NfPrunedNode`) and peers lagging >100k blocks behind our
    /// ledger are ranked after archival peers for block / dependency queries.
    pub fn observe_peer_telemetry(&self, channel_id: ChannelId, maker: u8, peer_block_count: u64) {
        const NF_PRUNED_NODE: u8 = 1;
        let lagging = peer_block_count.saturating_add(100_000) < self.ledger.block_count() as u64;
        let deprioritized = maker == NF_PRUNED_NODE || lagging;
        self.state
            .lock()
            .scoring
            .observe_telemetry(channel_id, deprioritized);
    }

    /// `true` while the local ledger lags the verified peer-telemetry median by more than
    /// `CATCH_UP_THRESHOLD_BLOCKS`. Local scheduling hint only.
    pub fn is_catching_up(&self) -> bool {
        crate::telemetry::is_catching_up(self.ledger.block_count() as u64)
    }

    pub fn prioritize_account(&self, account: &Account) {
        let inserted = self
            .state
            .lock()
            .candidate_accounts
            .priority_set(account, crate::bootstrap::state::CandidateAccounts::PRIORITY_MAX);

        if inserted {
            self.priority_inserted()
        } else {
            self.priority_insertion_failed()
        };
    }

    pub fn stop(&self) {
        {
            let mut guard = self.state.lock();
            guard.stopped = true;
        }
        self.state_changed.notify_all();

        self.requesters.stop();

        let threads = self.threads.lock().take();
        if let Some(threads) = threads {
            threads.cleanup.join().unwrap();
        }
    }

    pub fn state(&self) -> MutexGuard<'_, BootstrapState> {
        self.state.lock()
    }

    pub fn prioritized(&self, account: &Account) -> bool {
        self.state
            .lock()
            .candidate_accounts
            .prioritized(account)
    }

    pub fn run_once(&self) {
        let mut cleanup = BootstrapCleanup::new(self.clock.clone(), self.stats.clone());
        let blocked_dependencies = {
            let mut state = self.state.lock();
            cleanup.cleanup(&mut state);
            state.candidate_accounts.blocked_dependencies()
        };

        let fulfilled = blocked_dependencies
            .into_iter()
            .filter(|(_, dependency)| self.ledger.any().block_exists_or_pruned(dependency))
            .collect::<alloc::vec::Vec<_>>();

        if !fulfilled.is_empty() {
            let mut state = self.state.lock();
            let mut unblocked = 0;
            for (account, dependency) in fulfilled {
                if state.candidate_accounts.unblock(account, Some(dependency)) {
                    unblocked += 1;
                }
            }
            if unblocked > 0 {
                self.stats.add(
                    StatType::BootstrapAccountSets,
                    DetailType::PriorityUnblocked,
                    unblocked as u64,
                );
            }
        }

        {
            let mut state = self.state.lock();
            let inserted = state.candidate_accounts.sync_dependencies();
            if inserted > 0 {
                self.stats.add(
                    StatType::BootstrapAccountSets,
                    DetailType::PriorityInsert,
                    inserted as u64,
                );
                self.stats.add(
                    StatType::BootstrapAccountSets,
                    DetailType::DependencySynced,
                    inserted as u64,
                );
            }
        }

        let prio_len = self.state.lock().candidate_accounts.priority_len();
        // Diagnostics: samples (every ~2 s) at which the priority queue was empty / low.
        self.stats.inc(StatType::BootstrapAccountSets, DetailType::Update);
        if prio_len == 0 {
            self.stats.inc(StatType::BootstrapAccountSets, DetailType::NextNone);
        } else if prio_len < 256 {
            self.stats.inc(StatType::BootstrapAccountSets, DetailType::Deprioritize);
        }
        // RSNano does not reseed accounts here: candidates come from the frontier scan,
        // block-driven priority_up, dependency/fork handling and startup only.

        self.state_changed.notify_all();
    }

    #[allow(dead_code)]
    fn run_timeouts(&self) {
        let mut cleanup = BootstrapCleanup::new(self.clock.clone(), self.stats.clone());
        let mut state = self.state.lock();
        while !state.stopped {
            cleanup.cleanup(&mut state);
            drop(state);
            self.state_changed.notify_all();

            state = self.state.lock();
            state = self
                .state_changed
                .wait_timeout_while(state, Duration::from_secs(1), |s| !s.stopped)
                .unwrap().0;
        }
    }

    async fn run_timeouts_async(self: Arc<Self>) {
        tracing::info!("Bootstrap timeout loop started");
        let mut cleanup = BootstrapCleanup::new(self.clock.clone(), self.stats.clone());
        let mut dep_cursor = rsnano_core::BlockHash::zero();
        loop {
            let (stopped, sampled_deps) = {
                let mut state = self.state.lock();
                if state.stopped {
                    (true, alloc::vec::Vec::new())
                } else {
                    cleanup.cleanup(&mut state);
                    let (deps, next_cursor) = state.candidate_accounts.sample_dependencies(dep_cursor, 4096);
                    dep_cursor = next_cursor;
                    (false, deps)
                }
            };
            if stopped {
                break;
            }
            if !sampled_deps.is_empty() {
                let any = self.ledger.any();
                let fulfilled: alloc::vec::Vec<_> = sampled_deps
                    .into_iter()
                    .filter(|dep| {
                        rsnano_ledger::block_may_exist(dep) && any.block_exists_or_pruned(dep)
                    })
                    .collect();
                drop(any);

                if !fulfilled.is_empty() {
                    let mut state = self.state.lock();
                    let mut unblocked = 0;
                    for dep in fulfilled {
                        unblocked += state.candidate_accounts.unblock_hash(&dep);
                    }
                    if unblocked > 0 {
                        self.stats.add(
                            StatType::BootstrapAccountSets,
                            DetailType::PriorityUnblocked,
                            unblocked as u64,
                        );
                    }
                }
            }
            kernel_common::async_rt::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Process `asc_pull_ack` message coming from network
    pub fn process(&self, message: AscPullAck, channel_id: ChannelId) {
        let now = self.clock.now();
        let result = self.response_handler.process(message, channel_id, now);
        match result {
            Ok(info) => {
                self.stats.inc(StatType::Bootstrap, DetailType::Reply);
                self.stats
                    .inc(StatType::BootstrapReply, info.query_type.into());
                self.stats.add(
                    StatType::Bootstrap,
                    DetailType::ProcessMs,
                    info.response_time.as_millis() as u64,
                );
                self.stats.sample(
                    Sample::BootstrapTagDuration,
                    info.response_time.as_millis() as i64,
                    (0, self.config.request_timeout.as_millis() as i64),
                );
            }
            Err(ProcessError::NoRunningQueryFound) => {
                self.stats.inc(StatType::Bootstrap, DetailType::MissingTag);
            }
            Err(ProcessError::InvalidResponseType) => {
                self.stats
                    .inc(StatType::Bootstrap, DetailType::InvalidResponseType);
            }
            Err(ProcessError::InvalidResponse) => {
                self.stats
                    .inc(StatType::Bootstrap, DetailType::InvalidResponse);
            }
        }
    }

    fn priority_inserted(&self) {
        self.stats
            .inc(StatType::BootstrapAccountSets, DetailType::PriorityInsert);
    }

    fn priority_insertion_failed(&self) {
        self.stats
            .inc(StatType::BootstrapAccountSets, DetailType::PrioritizeFailed);
    }

    pub fn inspect_blocks(&self, batch: &[ProcessedResult]) {
        self.block_inspector.inspect(batch);
        self.state_changed.notify_all();
    }

    pub fn unblock_batch(&self, accounts: impl IntoIterator<Item = Account>) {
        let mut guard = self.state.lock();
        for account in accounts {
            guard.candidate_accounts.unblock(account, None);
        }
    }

    pub fn is_active(&self) -> bool {
        let guard = self.state.lock();
        let active = guard.candidate_accounts.priority_len() > 0
            || guard.candidate_accounts.blocked_len() > 0
            || guard.running_queries.len() > 0
            || !guard.frontier_scan.is_done();
        
        if active {
             tracing::debug!("Bootstrapper is active: prio={}, blocked={}, queries={}, frontier_done={}",
                guard.candidate_accounts.priority_len(),
                guard.candidate_accounts.blocked_len(),
                guard.running_queries.len(),
                guard.frontier_scan.is_done()
            );
        }
        active
    }

    pub fn is_bootstrapping(&self) -> bool {
        self.ledger.rep_weights.use_bootstrap_weights()
    }
}

impl Drop for Bootstrapper {
    fn drop(&mut self) {
        // All threads must be stopped before destruction
        debug_assert!(self.threads.lock().is_none());
    }
}

impl ContainerInfoProvider for Bootstrapper {
    fn container_info(&self) -> ContainerInfo {
        #[cfg(test)]
        let Some(guard) = Some(self.state.lock()) else {
            unreachable!()
        };
        #[cfg(not(test))]
        let Some(guard) = self.state.try_lock() else {
            return ContainerInfo::default();
        };
        guard.container_info()
    }
}

impl StatsSource for Bootstrapper {
    fn collect_stats(&self, result: &mut StatsCollection) {
        self.requesters.collect_stats(result);
    }
}

pub trait BootstrapExt {
    fn start(&self);
}

impl BootstrapExt for Arc<Bootstrapper> {
    fn start(&self) {
        debug_assert!(self.threads.lock().is_none());

        if !self.config.enable {
            warn!("Ascending bootstrap is disabled");
            return;
        }

        self.requesters.start();

        let self_l = Arc::clone(self);
        kernel_common::async_rt::spawn_named(
            async move {
                self_l.run_timeouts_async().await;
            },
            Some("Bootstrap clean"),
        );
    }
}

pub(crate) struct BootstrapperCleanup(pub Arc<Bootstrapper>);

impl DeadChannelCleanupStep for BootstrapperCleanup {
    fn clean_up_dead_channels(&self, dead_channel_ids: &[ChannelId]) {
        self.0
            .state
            .lock()
            .scoring
            .clean_up_dead_channels(dead_channel_ids);
    }
}
