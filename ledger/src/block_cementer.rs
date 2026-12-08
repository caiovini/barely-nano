use alloc::{collections::VecDeque, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use rsnano_core::{Account, BlockHash, ConfirmationHeightInfo, SavedBlock};
use rsnano_stats::{DetailType, Direction, StatType, Stats};
use rsnano_ledger_store::BtreeStore;

use crate::{CementingObserver, LedgerConstants};

const MAX_CEMENT_STACK: usize = 16_384;
const MAX_CEMENT_VISITED: usize = 65_536;
const MAX_CEMENT_CONF_CACHE: usize = 32_768;

/// Cements Blocks in the ledger
pub(crate) struct BlockCementer<'a> {
    constants: &'a LedgerConstants,
    store: &'a BtreeStore,
    stats: &'a Stats,
}

impl<'a> BlockCementer<'a> {
    pub(crate) fn new(
        store: &'a BtreeStore,
        constants: &'a LedgerConstants,
        stats: &'a Stats,
    ) -> Self {
        Self {
            store,
            constants,
            stats,
        }
    }

    pub(crate) fn confirm(
        &self,
        target_hash: BlockHash,
        max_blocks: usize,
    ) -> Vec<SavedBlock> {
        struct CollectObserver {
            out: Vec<SavedBlock>,
        }
        impl CementingObserver for CollectObserver {
            fn batch_confirmed(&mut self, blocks: Vec<(SavedBlock, BlockHash)>) {
                self.out.extend(blocks.into_iter().map(|(b, _)| b));
            }
        }
        let stopped = AtomicBool::new(false);
        let mut obs = CollectObserver { out: Vec::new() };
        self.confirm_batch_internal([&target_hash], &stopped, max_blocks, true, &mut obs);
        obs.out
    }

    pub(crate) fn confirm_batch<'b, O>(
        &self,
        batch: impl IntoIterator<Item = &'b BlockHash>,
        stopped: &AtomicBool,
        max_blocks: usize,
        cementing_observer: &mut O,
    ) where
        O: CementingObserver,
    {
        self.confirm_batch_internal(batch, stopped, max_blocks, false, cementing_observer);
    }

    fn confirm_batch_internal<'b, O>(
        &self,
        batch: impl IntoIterator<Item = &'b BlockHash>,
        stopped: &AtomicBool,
        max_blocks: usize,
        stop_after_one_chunk: bool,
        cementing_observer: &mut O,
    ) where
        O: CementingObserver,
    {
        let targets: Vec<BlockHash> = batch.into_iter().copied().collect();
        if targets.is_empty() {
            return;
        }
        let cap = targets.len();
        let mut conf_heights: hashbrown::HashMap<Account, Option<ConfirmationHeightInfo>> =
            hashbrown::HashMap::with_capacity(cap);
        let mut visited: hashbrown::HashSet<BlockHash> = hashbrown::HashSet::with_capacity(cap);
        let mut dirty_heights: hashbrown::HashMap<Account, ConfirmationHeightInfo> =
            hashbrown::HashMap::with_capacity(cap);
        let mut sorted_dirty: Vec<(Account, ConfirmationHeightInfo)> = Vec::with_capacity(cap);
        let mut confirmed: Vec<(SavedBlock, BlockHash)> = Vec::with_capacity(cap.min(max_blocks));
        let mut stack: VecDeque<(SavedBlock, bool)> = VecDeque::with_capacity(16);
        let stack_cap = MAX_CEMENT_STACK;

        // Pre-fetch target blocks in sorted 3-stripe parallel across Cluster 1 (Harts 5, 6, 7)
        let (sorted_targets, prefetched_targets) = if cap >= 8 {
            let mut st = targets.clone();
            st.sort_unstable();
            st.dedup();
            let pf = crate::prefetch_cement_blocks_parallel(self.store, &st);
            (st, pf)
        } else {
            (Vec::new(), Vec::new())
        };

        let flush_chunk = |store: &BtreeStore,
                           dirty: &mut hashbrown::HashMap<Account, ConfirmationHeightInfo>,
                           sorted_buf: &mut Vec<(Account, ConfirmationHeightInfo)>,
                           chunk_count: &mut u64| {
            if *chunk_count > 0 {
                let inc = *chunk_count;
                *chunk_count = 0;
                let max_conf = store.cache.block_count.load(Ordering::Relaxed);
                let _ = store.cache.confirmed_count.fetch_update(
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                    |c| Some(c.saturating_add(inc).min(max_conf)),
                );
            }
            if !dirty.is_empty() {
                sorted_buf.clear();
                sorted_buf.extend(dirty.drain());
                sorted_buf.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                crate::flush_conf_heights_parallel(store, sorted_buf);
            }
        };

        let mut chunk_confirmed_count = 0u64;

        for target_hash in targets {
            if stopped.load(Ordering::Relaxed) {
                break;
            }
            if visited.contains(&target_hash) {
                continue;
            }
            let target_opt = if !sorted_targets.is_empty() {
                sorted_targets
                    .binary_search(&target_hash)
                    .ok()
                    .and_then(|idx| prefetched_targets[idx].clone())
            } else {
                self.store.block.get(&target_hash)
            };
            let Some(target_block) = target_opt else {
                continue;
            };
            if Self::is_block_confirmed_cached(self.store, &mut conf_heights, &target_block) {
                if visited.len() < MAX_CEMENT_VISITED {
                    visited.insert(target_hash);
                }
                continue;
            }

            stack.clear();
            stack.push_back((target_block, false));
            #[cfg(not(test))]
            let mut walk_steps = 0usize;
            while !stack.is_empty() {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                #[cfg(not(test))]
                {
                    walk_steps += 1;
                    if (walk_steps & 4095) == 0 {
                        kernel_common::watchdog::heartbeat_hart6(kernel_common::clint::mtime());
                    }
                }
                let hash = stack.back().unwrap().0.hash();
                if visited.contains(&hash) {
                    stack.pop_back();
                    continue;
                }

                if !stack.back().unwrap().1 {
                    // Forward-from-frontier fast path for deep unconfirmed account chains:
                    // When `block.height() > conf_height + 1`, step forward from
                    // `conf_height.frontier` (or `account_info.open_block` when `conf_height == 0`)
                    // via `store.successors` so we cement each block immediately in O(1) stack
                    // space instead of walking millions of blocks backwards before cementing 1.
                    let (top_account, top_height, top_hash) = {
                        let b = &stack.back().unwrap().0;
                        (b.account(), b.height(), b.hash())
                    };
                    let conf_info =
                        Self::get_conf_height_cached(self.store, &mut conf_heights, &top_account);
                    let conf_height = conf_info.as_ref().map(|i| i.height).unwrap_or(0);
                    if top_height <= conf_height {
                        stack.pop_back();
                        if visited.len() < MAX_CEMENT_VISITED {
                            visited.insert(top_hash);
                        }
                        continue;
                    }
                    if top_height > conf_height.saturating_add(1) {
                        let (expected_prev, next_hash_opt) = if conf_height == 0 {
                            let open = self
                                .store
                                .account
                                .get(&top_account)
                                .map(|a| a.open_block)
                                .filter(|h| !h.is_zero());
                            (BlockHash::zero(), open)
                        } else {
                            let frontier = conf_info.as_ref().unwrap().frontier;
                            (frontier, self.store.successors.get(&frontier))
                        };
                        if let Some(next_hash) = next_hash_opt {
                            if next_hash != top_hash && !visited.contains(&next_hash) {
                                if let Some(next_block) = self.store.block.get(&next_hash) {
                                    if next_block.account() == top_account
                                        && next_block.previous() == expected_prev
                                        && next_block.height() == conf_height + 1
                                        && next_block.height() < top_height
                                    {
                                        self.stats.inc(
                                            StatType::ConfirmationHeight,
                                            DetailType::DependentUnconfirmed,
                                        );
                                        if stack.len() >= stack_cap {
                                            stack.pop_front();
                                        }
                                        // Keep `(target, false)` on the stack so once `next_block`
                                        // is cemented we advance to `conf_height + 2`, etc.
                                        stack.push_back((next_block, false));
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    let dependents = {
                        let (block, dependents_checked) = stack.back_mut().unwrap();
                        *dependents_checked = true;
                        block.dependent_blocks(
                            &self.constants.epochs,
                            &self.constants.genesis_account,
                        )
                    };

                    let mut pushed = false;
                    for dependent in dependents.iter() {
                        if !dependent.is_zero() && !visited.contains(dependent) {
                            let dep_opt = if !sorted_targets.is_empty() {
                                sorted_targets
                                    .binary_search(dependent)
                                    .ok()
                                    .and_then(|idx| prefetched_targets[idx].clone())
                                    .or_else(|| self.store.block.get(dependent))
                            } else {
                                self.store.block.get(dependent)
                            };
                            if let Some(dep_block) = dep_opt {
                                if !Self::is_block_confirmed_cached(
                                    self.store,
                                    &mut conf_heights,
                                    &dep_block,
                                ) {
                                    self.stats.inc(
                                        StatType::ConfirmationHeight,
                                        DetailType::DependentUnconfirmed,
                                    );

                                    if stack.len() >= stack_cap {
                                        stack.pop_front();
                                    }
                                    stack.push_back((dep_block, false));
                                    pushed = true;
                                } else if visited.len() < MAX_CEMENT_VISITED {
                                    visited.insert(*dependent);
                                }
                            } else if visited.len() < MAX_CEMENT_VISITED {
                                visited.insert(*dependent);
                            }
                        }
                    }

                    if pushed {
                        continue;
                    }
                }

                let (block, _) = stack.pop_back().unwrap();
                if visited.len() < MAX_CEMENT_VISITED {
                    visited.insert(hash);
                }
                if !Self::is_block_confirmed_cached(self.store, &mut conf_heights, &block) {
                    let account = block.account();
                    let delta = if self.store.pruned.has_pruned() {
                        let prev_height = conf_heights
                            .get(&account)
                            .and_then(|c| c.as_ref().map(|i| i.height))
                            .unwrap_or(0);
                        block.height().saturating_sub(prev_height)
                    } else {
                        1
                    };
                    let conf_height = ConfirmationHeightInfo::new(block.height(), hash);

                    conf_heights.insert(account, Some(conf_height.clone()));
                    dirty_heights.insert(account, conf_height);
                    chunk_confirmed_count += delta;

                    self.stats.add_dir(
                        StatType::ConfirmationHeight,
                        DetailType::BlocksConfirmed,
                        Direction::In,
                        1,
                    );

                    confirmed.push((block, target_hash));
                }

                if confirmed.len() >= max_blocks {
                    flush_chunk(
                        self.store,
                        &mut dirty_heights,
                        &mut sorted_dirty,
                        &mut chunk_confirmed_count,
                    );
                    cementing_observer.batch_confirmed(core::mem::take(&mut confirmed));
                    if visited.len() > MAX_CEMENT_VISITED {
                        visited.clear();
                    }
                    if conf_heights.len() > MAX_CEMENT_CONF_CACHE {
                        conf_heights.clear();
                    }
                    #[cfg(not(test))]
                    {
                        kernel_common::watchdog::heartbeat_hart6(kernel_common::clint::mtime());
                        if kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT
                            .load(Ordering::Acquire)
                        {
                            let _ = kernel_common::storage::wal::checkpoint_urgent();
                        }
                    }
                    if stop_after_one_chunk {
                        return;
                    }
                }
            }
        }

        flush_chunk(
            self.store,
            &mut dirty_heights,
            &mut sorted_dirty,
            &mut chunk_confirmed_count,
        );
        if !confirmed.is_empty() {
            cementing_observer.batch_confirmed(confirmed);
        }
    }

    #[inline(always)]
    fn get_conf_height_cached(
        store: &BtreeStore,
        conf_heights: &mut hashbrown::HashMap<Account, Option<ConfirmationHeightInfo>>,
        account: &Account,
    ) -> Option<ConfirmationHeightInfo> {
        if let Some(entry) = conf_heights.get(account) {
            return entry.clone();
        }
        let fetched = store.confirmation_height.get(account);
        if conf_heights.len() < MAX_CEMENT_CONF_CACHE {
            conf_heights.insert(*account, fetched.clone());
        }
        fetched
    }

    #[inline(always)]
    fn is_block_confirmed_cached(
        store: &BtreeStore,
        conf_heights: &mut hashbrown::HashMap<Account, Option<ConfirmationHeightInfo>>,
        block: &SavedBlock,
    ) -> bool {
        let account = block.account();
        Self::get_conf_height_cached(store, conf_heights, &account)
            .map_or(false, |info| block.height() <= info.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ledger;
    use rsnano_core::{Amount, PrivateKey, StateBlockArgs};

    fn test_ledger_with_genesis() -> (spin::MutexGuard<'static, ()>, Ledger) {
        let guard = crate::ledger::slotted_btree_tests::SHARD_TEST_LOCK.lock();
        let shard_count = kernel_common::storage::SHARD_COUNT;
        let storage_mb = ((shard_count * 128 + 16) * 4 + 1023) / 1024 + 4;
        let storage = alloc::sync::Arc::new(spin::Mutex::new(
            kernel_common::storage::StorageContext::new_ramdisk(storage_mb),
        ));
        for i in 0..shard_count {
            let bpm = kernel_common::storage::bpm::BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() =
                Some(kernel_common::storage::btree::BTree::new(bpm));
        }
        let mut constants = LedgerConstants::unit_test();
        constants.work.epoch_1 = 0;
        constants.work.epoch_2 = 0;
        constants.work.epoch_2_receive = 0;
        constants.work.base = 0;
        let ledger = Ledger::new(
            BtreeStore::new(),
            constants,
            Amount::zero(),
            alloc::sync::Arc::new(crate::RepWeightCache::new()),
            alloc::sync::Arc::new(Stats::default()),
            1,
        )
        .unwrap();
        (guard, ledger)
    }

    #[test]
    fn forward_cementing_handles_deep_chain_and_cross_account_receive() {
        let (_guard, ledger) = test_ledger_with_genesis();
        let genesis_key = rsnano_core::DEV_GENESIS_KEY.clone();
        let genesis_acc = genesis_key.public_key().as_account();
        let mut prev_genesis = ledger.constants.genesis_block.hash();
        let mut bal_genesis = Amount::MAX;

        // Build a 10-block send chain on genesis to account B, then a 10-block chain on B,
        // and a receive on genesis from B's 10th block to test cross-account forward recursion.
        let key_b = PrivateKey::from(42);
        let acc_b = key_b.public_key().as_account();
        let mut send_hashes = Vec::new();
        for _ in 0..10 {
            bal_genesis -= Amount::raw(100);
            let b: rsnano_core::Block = StateBlockArgs {
                key: &genesis_key,
                previous: prev_genesis,
                representative: genesis_key.public_key(),
                balance: bal_genesis,
                link: acc_b.into(),
                work: 0.into(),
            }
            .into();
            let h = b.hash();
            ledger.process_one(&b).unwrap();
            prev_genesis = h;
            send_hashes.push(h);
        }

        // Open B with send_hashes[0], receive send_hashes[1..10], then send back to genesis
        let mut prev_b = BlockHash::zero();
        let mut bal_b = Amount::zero();
        for sh in send_hashes {
            bal_b += Amount::raw(100);
            let b: rsnano_core::Block = StateBlockArgs {
                key: &key_b,
                previous: prev_b,
                representative: key_b.public_key(),
                balance: bal_b,
                link: sh.into(),
                work: 0.into(),
            }
            .into();
            let h = b.hash();
            ledger.process_one(&b).unwrap();
            prev_b = h;
        }
        bal_b -= Amount::raw(50);
        let send_back: rsnano_core::Block = StateBlockArgs {
            key: &key_b,
            previous: prev_b,
            representative: key_b.public_key(),
            balance: bal_b,
            link: genesis_acc.into(),
            work: 0.into(),
        }
        .into();
        let send_back_hash = send_back.hash();
        ledger.process_one(&send_back).unwrap();

        bal_genesis += Amount::raw(50);
        let recv_genesis: rsnano_core::Block = StateBlockArgs {
            key: &genesis_key,
            previous: prev_genesis,
            representative: genesis_key.public_key(),
            balance: bal_genesis,
            link: send_back_hash.into(),
            work: 0.into(),
        }
        .into();
        let final_hash = recv_genesis.hash();
        ledger.process_one(&recv_genesis).unwrap();

        // Cement final_hash with small chunk size (4) to exercise multi-chunk forward cementing
        struct Recorder(Vec<BlockHash>);
        impl CementingObserver for Recorder {
            fn batch_confirmed(&mut self, blocks: Vec<(SavedBlock, BlockHash)>) {
                self.0.extend(blocks.into_iter().map(|(b, _)| b.hash()));
            }
        }
        let stopped = AtomicBool::new(false);
        let mut rec = Recorder(Vec::new());
        ledger.confirm_batch([&final_hash], &stopped, 4, &mut rec);

        // All 11 new blocks on genesis + 11 blocks on B = 22 blocks cemented
        assert_eq!(rec.0.len(), 22);
        let pos_send_back = rec.0.iter().position(|h| *h == send_back_hash).unwrap();
        let pos_final = rec.0.iter().position(|h| *h == final_hash).unwrap();
        assert!(pos_send_back < pos_final, "send must be cemented before receive");
        assert_eq!(ledger.store.confirmation_height.get(&genesis_acc).unwrap().height, 12);
        assert_eq!(ledger.store.confirmation_height.get(&acc_b).unwrap().height, 11);
    }

    #[test]
    fn forward_cementing_falls_back_cleanly_when_successor_missing() {
        let (_guard, ledger) = test_ledger_with_genesis();
        let genesis_key = rsnano_core::DEV_GENESIS_KEY.clone();
        let genesis_acc = genesis_key.public_key().as_account();
        let mut prev = ledger.constants.genesis_block.hash();
        let mut bal = Amount::MAX;
        let mut hashes = Vec::new();
        for _ in 0..8 {
            bal -= Amount::raw(1);
            let b: rsnano_core::Block = StateBlockArgs {
                key: &genesis_key,
                previous: prev,
                representative: genesis_key.public_key(),
                balance: bal,
                link: Account::from(99).into(),
                work: 0.into(),
            }
            .into();
            let h = b.hash();
            ledger.process_one(&b).unwrap();
            prev = h;
            hashes.push(h);
        }

        // Delete a mid-chain successor link to force fallback to backward DFS
        ledger.store.successors.del(&hashes[2]);

        let cemented = ledger.confirm(*hashes.last().unwrap());
        assert_eq!(cemented.len(), 8);
        assert_eq!(ledger.store.confirmation_height.get(&genesis_acc).unwrap().height, 9);
    }
}
