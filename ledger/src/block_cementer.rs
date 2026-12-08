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
    fn is_block_confirmed_cached(
        store: &BtreeStore,
        conf_heights: &mut hashbrown::HashMap<Account, Option<ConfirmationHeightInfo>>,
        block: &SavedBlock,
    ) -> bool {
        let account = block.account();
        if let Some(entry) = conf_heights.get(&account) {
            return entry.as_ref().map_or(false, |info| block.height() <= info.height);
        }
        let fetched = store.confirmation_height.get(&account);
        let confirmed = fetched
            .as_ref()
            .map_or(false, |info| block.height() <= info.height);
        if conf_heights.len() < MAX_CEMENT_CONF_CACHE {
            conf_heights.insert(account, fetched);
        }
        confirmed
    }
}
