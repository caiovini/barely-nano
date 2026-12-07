mod election_schedulers_plugin;
mod hinted_scheduler;
mod manual_scheduler;
mod optimistic_scheduler;
pub mod priority;

pub(crate) use election_schedulers_plugin::*;
pub use hinted_scheduler::*;
pub use manual_scheduler::*;
pub use optimistic_scheduler::*;

use alloc::{boxed::Box, sync::Arc};
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;

use rsnano_core::{
    Account, AccountInfo, BlockHash, ConfirmationHeightInfo, Networks, SavedBlock,
    utils::{ContainerInfo, ContainerInfoProvider},
};
use rsnano_ledger::{AnySet, ConfirmedSet, Ledger};
use rsnano_nullable_clock::SteadyClock;
use rsnano_output_tracker::{OutputListenerMt, OutputTrackerMt};
use rsnano_stats::{Stats, StatsCollection, StatsSource};

use super::{ActiveElectionsContainer, VoteCache};
use crate::{
    block_processing::ProcessedResult,
    cementation::ConfirmingSet,
    config::{NetworkConstants, NodeConfig},
    representatives::OnlineReps,
};
use priority::{PriorityScheduler, PrioritySchedulerExt};

pub struct ElectionSchedulers {
    pub priority: Arc<PriorityScheduler>,
    pub optimistic: Arc<OptimisticScheduler>,
    pub hinted: Arc<HintedScheduler>,
    pub manual: Arc<ManualScheduler>,
    notify_listener: OutputListenerMt<()>,
    #[allow(dead_code)]
    config: NodeConfig,
    ledger: Arc<Ledger>,
    activate_successors_listener: OutputListenerMt<SavedBlock>,
}

impl ElectionSchedulers {
    pub fn new(
        config: NodeConfig,
        network_constants: NetworkConstants,
        active_elections: Arc<RwLock<ActiveElectionsContainer>>,
        ledger: Arc<Ledger>,
        stats: Arc<Stats>,
        vote_cache: Arc<Mutex<VoteCache>>,
        confirming_set: Arc<ConfirmingSet>,
        online_reps: Arc<Mutex<OnlineReps>>,
        clock: Arc<SteadyClock>,
        is_bootstrap_active: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let hinted = Arc::new(HintedScheduler::new(
            config.hinted_scheduler.clone(),
            active_elections.clone(),
            ledger.clone(),
            stats.clone(),
            vote_cache.clone(),
            confirming_set.clone(),
            online_reps.clone(),
            clock.clone(),
        ));

        let manual = Arc::new(ManualScheduler::new(
            stats.clone(),
            active_elections.clone(),
            clock.clone(),
            ledger.clone(),
        ));

        let optimistic = Arc::new(OptimisticScheduler::new(
            config.optimistic_scheduler.clone(),
            stats.clone(),
            active_elections.clone(),
            network_constants,
            ledger.clone(),
            confirming_set.clone(),
            clock.clone(),
        ));

        let priority = Arc::new(PriorityScheduler::new(
            config.priority_bucket.clone(),
            stats.clone(),
            active_elections.clone(),
            clock,
            is_bootstrap_active,
        ));

        Self {
            priority,
            optimistic,
            hinted,
            manual,
            notify_listener: OutputListenerMt::new(),
            config,
            ledger,
            activate_successors_listener: Default::default(),
        }
    }

    pub fn new_null() -> Self {
        let config = NodeConfig::new_test_instance();
        let network_constants = NetworkConstants::for_network(Networks::NanoLiveNetwork);
        let active_elections = Arc::new(RwLock::new(ActiveElectionsContainer::default()));
        let ledger = Arc::new(Ledger::new_null());
        let stats = Arc::new(Stats::default());
        let vote_cache = Arc::new(Mutex::new(VoteCache::new(
            Default::default(),
            stats.clone(),
        )));
        let confirming_set = Arc::new(ConfirmingSet::new_null());
        let online_reps = Arc::new(Mutex::new(OnlineReps::new_test_instance()));
        let clock = Arc::new(SteadyClock::new_null());

        Self::new(
            config,
            network_constants,
            active_elections,
            ledger,
            stats,
            vote_cache,
            confirming_set,
            online_reps,
            clock,
            Box::new(|| false),
        )
    }

    pub fn track_activate_successors(&self) -> Arc<OutputTrackerMt<SavedBlock>> {
        self.activate_successors_listener.track()
    }

    /// Does the block exist in any of the schedulers
    pub fn contains(&self, hash: &BlockHash) -> bool {
        self.manual.contains(hash) || self.priority.contains(hash)
    }

    pub fn activate_backlog(
        &self,
        any: &impl AnySet,
        account: &Account,
        account_info: &AccountInfo,
        conf_info: &ConfirmationHeightInfo,
    ) {
        self.optimistic.activate(account, account_info, conf_info);
        self.priority
            .activate_with_info(any, account, account_info, conf_info);
    }

    pub fn run_once(&self) {
        self.priority.run_one();
        self.optimistic.run_once();
        self.hinted.run_once();
        self.manual.run_once();
    }

    fn activate_account(&self, any: &impl AnySet, account: &Account) {
        if let Some(account_info) = any.get_account(account) {
            let conf_info = any
                .confirmed()
                .get_conf_info(account)
                .unwrap_or_default();
            if conf_info.height < account_info.block_count {
                self.optimistic.activate(account, &account_info, &conf_info);
                self.priority
                    .activate_with_info(any, account, &account_info, &conf_info);
            }
        }
    }

    pub fn activate_accounts_with_fresh_blocks(&self, processed: &[ProcessedResult]) {
        let any = self.ledger.any();
        let mut seen = alloc::collections::BTreeSet::new();
        for result in processed {
            if result.status.is_ok() {
                let account = result.saved_block().unwrap().account();
                if seen.insert(account) {
                    self.activate_account(&any, &account);
                }
            }
        }
    }

    pub fn notify(&self) {
        self.notify_listener.emit(());
        self.priority.notify();
        self.hinted.notify();
        self.optimistic.notify();
    }

    pub fn add_manual(&self, block: SavedBlock) {
        self.manual.push(block);
    }

    pub fn activate_successors<'a>(&self, confirmed: impl IntoIterator<Item = &'a SavedBlock>) {
        // Activate successors of confirmed blocks (deduplicating accounts across the batch).
        // Cap immediate destination-account activations per batch in production so cementing a
        // deep distribution chain (e.g. 50,000 faucet sends) cannot stall an async executor hart
        // on tens of thousands of cold NVMe B-Tree lookups; `BacklogScan` activates any remaining
        // unconfirmed destination accounts at a bounded pace.
        const MAX_DEST_ACTIVATIONS_PER_BATCH: usize = 256;
        self.priority.invalidate_dep_cache();
        let any = self.ledger.any();
        let tracked = self.activate_successors_listener.is_tracked();
        let on_hart0 = kernel_common::uart::current_hart_id() == 0;
        let mut seen = alloc::collections::BTreeSet::new();
        let mut dest_activations = 0usize;
        let mut total_activations = 0usize;
        for block in confirmed {
            if tracked {
                self.activate_successors_listener.emit(block.clone());
            }
            let account = block.account();
            if seen.insert(account) {
                self.activate_account(&any, &account);
                total_activations += 1;
                if on_hart0 && (total_activations & 63) == 0 {
                    let now = kernel_common::clint::mtime();
                    kernel_common::watchdog::heartbeat_hart0(now);
                    kernel_common::watchdog::kick();
                }
            }
            if let Some(destination) = block.destination() {
                if block.is_send()
                    && !destination.is_zero()
                    && (cfg!(test) || dest_activations < MAX_DEST_ACTIVATIONS_PER_BATCH)
                    && seen.insert(destination)
                {
                    self.activate_account(&any, &destination);
                    dest_activations += 1;
                    total_activations += 1;
                    if on_hart0 && (total_activations & 63) == 0 {
                        let now = kernel_common::clint::mtime();
                        kernel_common::watchdog::heartbeat_hart0(now);
                        kernel_common::watchdog::kick();
                    }
                }
            }
        }
    }

    pub fn start(&self) {
        self.priority.start();
        self.optimistic.start();
        self.hinted.start();
        self.manual.start();
    }

    pub fn track_notify(&self) -> Arc<OutputTrackerMt<()>> {
        self.notify_listener.track()
    }

    pub fn stop(&self) {
        self.hinted.stop();
        self.manual.stop();
        self.optimistic.stop();
        self.priority.stop();
    }
}

impl ContainerInfoProvider for ElectionSchedulers {
    fn container_info(&self) -> ContainerInfo {
        ContainerInfo::builder()
            .node("hinted", self.hinted.container_info())
            .node("manual", self.manual.container_info())
            .node("optimistic", self.optimistic.container_info())
            .node("priority", self.priority.container_info())
            .finish()
    }
}

impl StatsSource for ElectionSchedulers {
    fn collect_stats(&self, result: &mut StatsCollection) {
        self.priority.collect_stats(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_track_successor_activation() {
        let schedulers = ElectionSchedulers::new_null();
        let tracker = schedulers.track_activate_successors();
        let block = SavedBlock::new_test_instance();

        schedulers.activate_successors([&block]);

        let output = tracker.output();
        assert_eq!(output, [block]);
    }
}
