use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;
use hashbrown::HashSet;
use spin::Mutex;

use tracing::{debug, info, warn};

use rsnano_core::{utils::UnixTimestamp, Account, BlockHash};
use rsnano_ledger::Ledger;
use rsnano_stats::{DetailType, StatType, Stats};

use crate::{
    config::NodeConfig,
    utils::{ThreadPool, ThreadPoolImpl},
    wallets::Wallets,
};

const ONGOING_CHUNK_WRITE_BATCH: usize = 256;
const ONGOING_CHUNK_READ_BATCH: u64 = 512;
const PROGRESS_LOG_INTERVAL: usize = 250_000;

struct OngoingPruningState {
    active: bool,
    target_finished: bool,
    bootstrap_weight_reached: bool,
    last_account: Account,
    pruning_targets: VecDeque<BlockHash>,
    exempt_accounts: HashSet<Account>,
    max_depth: u64,
    cutoff_time: UnixTimestamp,
    pruned_in_pass: usize,
    last_logged_pruned: usize,
}

impl OngoingPruningState {
    fn new() -> Self {
        Self {
            active: false,
            target_finished: false,
            bootstrap_weight_reached: false,
            last_account: Account::from(1),
            pruning_targets: VecDeque::new(),
            exempt_accounts: HashSet::new(),
            max_depth: u64::MAX,
            cutoff_time: UnixTimestamp::MAX,
            pruned_in_pass: 0,
            last_logged_pruned: 0,
        }
    }
}

pub struct LedgerPruning {
    config: NodeConfig,
    ledger: Arc<Ledger>,
    wallets: Arc<Wallets>,
    stopped: AtomicBool,
    workers: Arc<dyn ThreadPool>,
    stats: Arc<Stats>,
    missing_frontiers_skipped: AtomicUsize,
    ongoing_state: Mutex<OngoingPruningState>,
}

impl LedgerPruning {
    pub fn new(
        config: NodeConfig,
        ledger: Arc<Ledger>,
        wallets: Arc<Wallets>,
        stats: Arc<Stats>,
    ) -> Self {
        Self {
            config,
            ledger,
            wallets,
            workers: Arc::new(ThreadPoolImpl::create(1, "Pruning")),
            stats,
            stopped: AtomicBool::new(false),
            missing_frontiers_skipped: AtomicUsize::new(0),
            ongoing_state: Mutex::new(OngoingPruningState::new()),
        }
    }

    pub fn missing_frontiers_skipped(&self) -> usize {
        self.missing_frontiers_skipped.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.workers.stop();
    }

    pub fn build_exempt_accounts(&self) -> HashSet<Account> {
        let mut exempt: HashSet<Account> = self
            .config
            .pruning_exempt_accounts
            .iter()
            .copied()
            .collect();
        self.wallets.collect_pruning_exempt_accounts(&mut exempt);
        exempt
    }

    pub fn ledger_pruning(&self, batch_size: u64, bootstrap_weight_reached: bool) {
        self.stats.inc(StatType::Pruning, DetailType::LedgerPruning);

        let max_depth = if self.config.max_pruning_depth != 0 {
            self.config.max_pruning_depth
        } else {
            u64::MAX
        };
        let cutoff_time: UnixTimestamp = if bootstrap_weight_reached {
            UnixTimestamp::now() - Duration::from_secs(self.config.max_pruning_age_s as u64)
        } else {
            UnixTimestamp::MAX
        };
        let exempt_accounts = self.build_exempt_accounts();
        let mut pruned_count = 0;
        let mut transaction_write_count = 0;
        let mut last_account = Account::from(1); // 0 Burn account is never opened. So it can be used to break loop
        let mut pruning_targets = VecDeque::new();
        let mut target_finished = false;
        while (transaction_write_count != 0 || !target_finished)
            && !self.stopped.load(Ordering::SeqCst)
        {
            // Search pruning targets
            while pruning_targets.len() < batch_size as usize
                && !target_finished
                && !self.stopped.load(Ordering::SeqCst)
            {
                self.stats
                    .inc(StatType::Pruning, DetailType::CollectTargets);
                target_finished = self.collect_ledger_pruning_targets_with_exempt(
                    &mut pruning_targets,
                    &mut last_account,
                    batch_size * 2,
                    max_depth,
                    cutoff_time,
                    &exempt_accounts,
                );
            }
            // Pruning write operation
            transaction_write_count = self
                .ledger
                .prune_batch(&mut pruning_targets, batch_size as usize);
            pruned_count += transaction_write_count;
        }

        info!("Recently pruned blocks: {}", pruned_count);
    }

    pub fn collect_ledger_pruning_targets(
        &self,
        pruning_targets: &mut VecDeque<BlockHash>,
        last_account: &mut Account,
        batch_read_size: u64,
        max_depth: u64,
        cutoff_time: UnixTimestamp,
    ) -> bool {
        let exempt_accounts = self.build_exempt_accounts();
        self.collect_ledger_pruning_targets_with_exempt(
            pruning_targets,
            last_account,
            batch_read_size,
            max_depth,
            cutoff_time,
            &exempt_accounts,
        )
    }

    pub fn collect_ledger_pruning_targets_with_exempt(
        &self,
        pruning_targets: &mut VecDeque<BlockHash>,
        last_account: &mut Account,
        batch_read_size: u64,
        max_depth: u64,
        cutoff_time: UnixTimestamp,
        exempt_accounts: &HashSet<Account>,
    ) -> bool {
        let mut read_operations = 0;
        let mut finish_transaction = false;
        let tx = self.ledger.store.tx_begin_read();
        let mut it = self
            .ledger
            .store
            .confirmation_height
            .iter_range(&tx, *last_account..);

        while let Some((account, info)) = it.next() {
            read_operations += 1;
            if info.height <= max_depth || exempt_accounts.contains(&account) {
                if read_operations >= batch_read_size {
                    *last_account = account.inc_or_max();
                    finish_transaction = true;
                    break;
                }
                continue;
            }
            let mut hash = info.frontier;
            let mut depth = 0;
            while !hash.is_zero() && depth < max_depth {
                if let Some(block) = self.ledger.store.block.get(&hash) {
                    if block.timestamp() > cutoff_time.into() || depth == 0 {
                        hash = block.previous();
                    } else {
                        break;
                    }
                } else {
                    if depth == 0 {
                        let skipped = self
                            .missing_frontiers_skipped
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        if skipped <= 4 || skipped % 1024 == 0 {
                            warn!(
                                "[pruning] Skipping unhealed confirmation_height frontier {} for account {} (skipped={})",
                                hash,
                                account.encode_account(),
                                skipped
                            );
                        } else {
                            debug!(
                                "[pruning] Skipping missing frontier {} for account {}",
                                hash,
                                account.encode_account()
                            );
                        }
                    }
                    hash = BlockHash::zero();
                    break;
                }
                depth += 1;
                if depth % 256 == 0 {
                    kernel_common::watchdog::kick();
                }
            }
            if !hash.is_zero() && !self.ledger.store.pruned.exists(&hash) {
                pruning_targets.push_back(hash);
            }
            read_operations += depth;
            if read_operations >= batch_read_size {
                *last_account = account.inc_or_max();
                finish_transaction = true;
                break;
            }
        }

        !finish_transaction || last_account.is_zero()
    }

    /// Executes one bounded cooperative chunk (`<= 256` pruned blocks / `<= 512` account reads)
    /// and returns `Some(next_delay)` when more chunks remain in the current pass, or `None` when
    /// the pass has completed across all shards.
    pub fn step_ongoing_pruning(&self) -> Option<Duration> {
        if self.stopped.load(Ordering::SeqCst) {
            return None;
        }
        // Yield immediately when the Buffer Pool or background WAL writer needs frame relief, or
        // while initial `LEDGER_RECOUNT` is running on Hart 4, so bootstrap, live block processing,
        // WebSocket broadcasts, and WAL flushes never contend with background pruning.
        if !cfg!(test)
            && rsnano_ledger::LEDGER_RECOUNT
                .try_lock()
                .map(|rc| rc.is_running())
                .unwrap_or(true)
        {
            return Some(Duration::from_secs(5));
        }
        if kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire)
            || (kernel_common::storage::bpm::NEED_CHECKPOINT.load(Ordering::Relaxed)
                && kernel_common::storage::wal::is_wal_bg_pending())
        {
            return Some(Duration::from_millis(50));
        }
        // Wait until peer telemetry has calibrated the wall clock / peer median, and while the
        // ledger is catching up (> `CATCH_UP_THRESHOLD_BLOCKS` behind the peer median), leave NVMe
        // bandwidth and Cluster 0/1 executor time to bootstrap and block processing.
        if !cfg!(test)
            && (rsnano_core::utils::wall_clock_offset_ms() == 0
                || crate::telemetry::is_catching_up(self.ledger.block_count() as u64))
        {
            self.stats.inc(StatType::Pruning, DetailType::Cooldown);
            return Some(Duration::from_secs(30));
        }

        let mut st = self.ongoing_state.lock();
        if !st.active {
            let bootstrap_weight_reached =
                self.ledger.block_count() as u64 >= self.ledger.bootstrap_weight_max_blocks();
            let max_depth = if self.config.max_pruning_depth != 0 {
                self.config.max_pruning_depth
            } else {
                u64::MAX
            };
            let wall_calibrated = rsnano_core::utils::wall_clock_offset_ms() != 0;
            if bootstrap_weight_reached && max_depth == u64::MAX && !wall_calibrated {
                // Age-only pruning requires a peer-calibrated Unix wall clock; retry in 15s.
                return Some(Duration::from_secs(15));
            }
            let cutoff_time = if bootstrap_weight_reached && wall_calibrated {
                UnixTimestamp::now() - Duration::from_secs(self.config.max_pruning_age_s as u64)
            } else {
                UnixTimestamp::MAX
            };
            st.active = true;
            st.target_finished = false;
            st.bootstrap_weight_reached = bootstrap_weight_reached;
            st.last_account = Account::from(1);
            st.pruning_targets.clear();
            st.exempt_accounts = self.build_exempt_accounts();
            st.max_depth = max_depth;
            st.cutoff_time = cutoff_time;
            st.pruned_in_pass = 0;
            st.last_logged_pruned = 0;
            self.stats.inc(StatType::Pruning, DetailType::LedgerPruning);
            info!(
                "[pruning] Starting cooperative ledger pruning pass (max_depth={}, age_s={})",
                self.config.max_pruning_depth, self.config.max_pruning_age_s
            );
        }

        if st.pruning_targets.len() < ONGOING_CHUNK_WRITE_BATCH && !st.target_finished {
            self.stats
                .inc(StatType::Pruning, DetailType::CollectTargets);
            let mut last_acc = st.last_account;
            let max_depth = st.max_depth;
            let cutoff_time = st.cutoff_time;
            let exempt = st.exempt_accounts.clone();
            let mut targets = core::mem::take(&mut st.pruning_targets);
            drop(st);

            let finished = self.collect_ledger_pruning_targets_with_exempt(
                &mut targets,
                &mut last_acc,
                ONGOING_CHUNK_READ_BATCH,
                max_depth,
                cutoff_time,
                &exempt,
            );

            st = self.ongoing_state.lock();
            st.pruning_targets = targets;
            st.last_account = last_acc;
            st.target_finished = finished;
        }

        let mut wrote = 0usize;
        if !st.pruning_targets.is_empty() && !self.stopped.load(Ordering::SeqCst) {
            let mut targets = core::mem::take(&mut st.pruning_targets);
            drop(st);

            wrote = self.ledger.prune_batch(&mut targets, ONGOING_CHUNK_WRITE_BATCH);

            st = self.ongoing_state.lock();
            st.pruning_targets = targets;
            st.pruned_in_pass += wrote;
            if st.pruned_in_pass.saturating_sub(st.last_logged_pruned) >= PROGRESS_LOG_INTERVAL {
                st.last_logged_pruned = st.pruned_in_pass;
                let total_pruned = self.ledger.pruned_count();
                let full_remaining = self.ledger.block_count().saturating_sub(total_pruned);
                info!(
                    "[pruning] Progress: +{} pruned this pass (total_pruned={}, full_blocks={})",
                    st.pruned_in_pass, total_pruned, full_remaining
                );
            }
        }

        if wrote != 0 || !st.pruning_targets.is_empty() || !st.target_finished {
            Some(Duration::from_millis(2))
        } else {
            let total_pass = st.pruned_in_pass;
            st.active = false;
            st.exempt_accounts.clear();
            info!("Recently pruned blocks: {}", total_pass);
            None
        }
    }
}

pub trait LedgerPruningExt {
    fn start(&self);
    fn ongoing_ledger_pruning(&self);
}

impl LedgerPruningExt for Arc<LedgerPruning> {
    fn start(&self) {
        let self_w = Arc::downgrade(self);
        // Delay initial pass by 15s after boot so peer handshakes, WebSocket subscriptions,
        // `TelemetryAck` wall-clock calibration, and initial `auto_repair` start without contention.
        self.workers.post_delayed(
            Duration::from_secs(15),
            Box::new(move || {
                if let Some(self_l) = self_w.upgrade() {
                    self_l.ongoing_ledger_pruning();
                }
            }),
        );
    }

    fn ongoing_ledger_pruning(&self) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let next_delay = match self.step_ongoing_pruning() {
            Some(step_delay) => step_delay,
            None => {
                let bootstrap_weight_reached =
                    self.ledger.block_count() as u64 >= self.ledger.bootstrap_weight_max_blocks();
                if bootstrap_weight_reached {
                    Duration::from_secs((self.config.max_pruning_age_s as u64).max(1))
                } else {
                    Duration::from_secs(
                        core::cmp::min(self.config.max_pruning_age_s as u64, 15 * 60).max(1),
                    )
                }
            }
        };
        let node_w = Arc::downgrade(self);
        self.workers.post_delayed(
            next_delay,
            Box::new(move || {
                if let Some(node) = node_w.upgrade() {
                    node.ongoing_ledger_pruning();
                }
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel_common::storage::{
        bpm::BufferPool, btree::BTree, init_wallet_storage, StorageContext, SHARDS, SHARD_COUNT,
        WALLET_SHARD,
    };
    use rsnano_core::{
        Amount, Block, BlockDetails, BlockSideband, ConfirmationHeightInfo, Epoch, Link,
        PrivateKey, RawKey, SavedBlock, StateBlockArgs, WalletId, WorkNonce,
    };
    use spin::Mutex;

    fn make_saved_block(
        key: &PrivateKey,
        previous: BlockHash,
        balance: Amount,
        height: u64,
        timestamp: u64,
    ) -> SavedBlock {
        let block: Block = StateBlockArgs {
            key,
            previous,
            representative: key.public_key(),
            balance,
            link: Link::zero(),
            work: WorkNonce::from(1),
        }
        .into();
        let sideband = BlockSideband {
            height,
            timestamp: timestamp.into(),
            details: BlockDetails::new(Epoch::Epoch2, true, false, false),
            ..BlockSideband::new_test_instance_for(&block)
        };
        SavedBlock::new(block, sideband)
    }

    #[test]
    fn merchant_and_stealth_accounts_exempt_from_pruning() {
        let _storage_guard = crate::wallets::TEST_STORAGE_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(8)));
        for i in 0..SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 64);
            *SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        *WALLET_SHARD.lock() = None;
        init_wallet_storage(storage.clone());

        let wallets = Arc::new(Wallets::new_null());
        let ledger = wallets.ledger.clone();
        ledger.enable_pruning();

        // 1. Non-exempt global account with 2 confirmed blocks
        let global_key = PrivateKey::from_bytes(&[0x11; 32]);
        let global_acc = global_key.account();
        let global_b1 = make_saved_block(&global_key, BlockHash::zero(), Amount::nano(10), 1, 100);
        let global_b2 = make_saved_block(&global_key, global_b1.hash(), Amount::nano(5), 2, 100);
        ledger.store.block.put(&global_b1);
        ledger.store.block.put(&global_b2);
        ledger.store.confirmation_height.put(
            &global_acc,
            &ConfirmationHeightInfo::new(2, global_b2.hash()),
        );

        // 2. Merchant treasury account configured in `pruning_exempt_accounts` with 2 confirmed blocks
        let treasury_key = PrivateKey::from_bytes(&[0x22; 32]);
        let treasury_acc = treasury_key.account();
        let treasury_b1 =
            make_saved_block(&treasury_key, BlockHash::zero(), Amount::nano(100), 1, 100);
        let treasury_b2 =
            make_saved_block(&treasury_key, treasury_b1.hash(), Amount::nano(90), 2, 100);
        ledger.store.block.put(&treasury_b1);
        ledger.store.block.put(&treasury_b2);
        ledger.store.confirmation_height.put(
            &treasury_acc,
            &ConfirmationHeightInfo::new(2, treasury_b2.hash()),
        );

        // 3. Stateless stealth invoice account (derived via POS wallet `next_ephemeral_account`)
        let cold_spend_raw = RawKey::from_bytes([0x33; 32]);
        let cold_spend_priv = PrivateKey::from(cold_spend_raw);
        let cold_spend_pub = cold_spend_priv.public_key();
        let scan_key = RawKey::from_bytes([0x44; 32]);

        let pos_wallet_id = WalletId::from(0x99);
        wallets.create(pos_wallet_id);
        {
            let guard = wallets.mutex.lock();
            let wallet = guard.get(&pos_wallet_id).unwrap();
            *wallet.seed.lock() = scan_key;
        }
        wallets
            .set_spend_public_key(&pos_wallet_id, Some(cold_spend_pub))
            .unwrap();

        let stealth_pub = wallets
            .next_ephemeral_account(&pos_wallet_id, Some(0))
            .unwrap();
        let stealth_acc = stealth_pub.as_account();
        let stealth_priv = PrivateKey::from_stealth(&cold_spend_raw, &scan_key, 0);
        assert_eq!(stealth_priv.account(), stealth_acc);

        let stealth_b1 =
            make_saved_block(&stealth_priv, BlockHash::zero(), Amount::nano(25), 1, 100);
        let stealth_b2 =
            make_saved_block(&stealth_priv, stealth_b1.hash(), Amount::nano(0), 2, 100);
        ledger.store.block.put(&stealth_b1);
        ledger.store.block.put(&stealth_b2);
        ledger.store.confirmation_height.put(
            &stealth_acc,
            &ConfirmationHeightInfo::new(2, stealth_b2.hash()),
        );

        // Configure pruning with max_pruning_depth = 1 and treasury_acc in pruning_exempt_accounts
        let mut config = NodeConfig::default();
        config.max_pruning_depth = 1;
        config.max_pruning_age_s = 0;
        config.pruning_exempt_accounts.push(treasury_acc);

        let stats = Arc::new(Stats::default());
        let pruning = LedgerPruning::new(config, ledger.clone(), wallets.clone(), stats);
        pruning.ledger_pruning(64, true);

        // Global account: block 1 (ancestor) was pruned; block 2 (frontier) remains
        assert!(ledger.store.block.get(&global_b1.hash()).is_none());
        assert!(ledger.store.pruned.exists(&global_b1.hash()));
        assert!(ledger.store.block.get(&global_b2.hash()).is_some());

        // Merchant treasury account: both block 1 and block 2 remain unpruned!
        assert!(ledger.store.block.get(&treasury_b1.hash()).is_some());
        assert!(!ledger.store.pruned.exists(&treasury_b1.hash()));
        assert!(ledger.store.block.get(&treasury_b2.hash()).is_some());

        // Stateless stealth invoice account: both block 1 and block 2 remain unpruned!
        assert!(ledger.store.block.get(&stealth_b1.hash()).is_some());
        assert!(!ledger.store.pruned.exists(&stealth_b1.hash()));
        assert!(ledger.store.block.get(&stealth_b2.hash()).is_some());

        *WALLET_SHARD.lock() = None;
        for i in 0..SHARD_COUNT {
            *SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn missing_frontier_at_depth_zero_does_not_panic_and_chunked_pruning_converges() {
        let _storage_guard = crate::wallets::TEST_STORAGE_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(32)));
        for i in 0..SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 64);
            *SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        *WALLET_SHARD.lock() = None;
        init_wallet_storage(storage.clone());

        let wallets = Arc::new(Wallets::new_null());
        let ledger = wallets.ledger.clone();
        ledger.enable_pruning();

        // 1. Hot-`cp` torn account whose `ConfirmationHeightInfo.frontier` is missing at `depth == 0`.
        let torn_acc = PrivateKey::from_bytes(&[0x01; 32]).account();
        ledger.store.confirmation_height.put(
            &torn_acc,
            &ConfirmationHeightInfo::new(5, BlockHash::from(0xBAD0_F00D_1234_5678u64)),
        );

        // 2. Healthy multi-block account with 8 confirmed blocks (`1..=7` prunable, `8` frontier).
        let healthy_key = PrivateKey::from_bytes(&[0x77; 32]);
        let healthy_acc = healthy_key.account();
        let mut chain = alloc::vec::Vec::new();
        let mut prev = BlockHash::zero();
        for h in 1..=8u64 {
            let blk = make_saved_block(&healthy_key, prev, Amount::nano((100 - h) as u128), h, 100);
            prev = blk.hash();
            ledger.store.block.put(&blk);
            chain.push(blk);
        }
        ledger.store.confirmation_height.put(
            &healthy_acc,
            &ConfirmationHeightInfo::new(8, chain[7].hash()),
        );

        let mut config = NodeConfig::default();
        config.max_pruning_depth = 1;
        config.max_pruning_age_s = 172_800;

        let stats = Arc::new(Stats::default());
        let pruning = LedgerPruning::new(config, ledger.clone(), wallets.clone(), stats);

        // Verify bounded `prune_batch` (`batch_size = 2`) walks `7 -> 1` across multiple calls
        // without losing ancestor continuation, and verify `step_ongoing_pruning` skips `torn_acc`
        // without panicking!
        while pruning.step_ongoing_pruning().is_some() {}

        assert_eq!(pruning.missing_frontiers_skipped(), 1);
        for h in 0..7usize {
            assert!(
                ledger.store.block.get(&chain[h].hash()).is_none(),
                "ancestor {} should be pruned",
                h + 1
            );
            assert!(ledger.store.pruned.exists(&chain[h].hash()));
        }
        assert!(ledger.store.block.get(&chain[7].hash()).is_some());
        assert!(!ledger.store.pruned.exists(&chain[7].hash()));

        // Also explicitly verify small `batch_size = 2` continuation on a second 6-block chain.
        let k2 = PrivateKey::from_bytes(&[0x88; 32]);
        let mut chain2 = alloc::vec::Vec::new();
        let mut p2 = BlockHash::zero();
        for h in 1..=6u64 {
            let blk = make_saved_block(&k2, p2, Amount::nano((50 - h) as u128), h, 100);
            p2 = blk.hash();
            ledger.store.block.put(&blk);
            chain2.push(blk);
        }
        let mut targets = VecDeque::new();
        targets.push_back(chain2[4].hash());
        assert_eq!(ledger.prune_batch(&mut targets, 2), 2);
        assert_eq!(targets.len(), 1);
        assert_eq!(ledger.prune_batch(&mut targets, 2), 2);
        assert_eq!(targets.len(), 1);
        assert_eq!(ledger.prune_batch(&mut targets, 2), 1);
        assert!(targets.is_empty());
        for h in 0..5usize {
            assert!(ledger.store.pruned.exists(&chain2[h].hash()));
        }
        assert!(ledger.store.block.get(&chain2[5].hash()).is_some());

        *WALLET_SHARD.lock() = None;
        for i in 0..SHARD_COUNT {
            *SHARDS[i].lock() = None;
        }
    }
}
