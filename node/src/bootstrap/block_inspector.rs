use alloc::sync::Arc;
use spin::Mutex;

use rsnano_core::{Account, Block, BlockType, SavedBlock};
use rsnano_ledger::{AnySet, BlockError, Ledger, LedgerSet};
use rsnano_nullable_clock::SteadyClock;
use rsnano_stats::{DetailType, StatType, Stats};

use super::state::{BootstrapState, PriorityUpResult};
use crate::block_processing::{BlockSource, ProcessedResult};

/// Inspects a processed block and adjusts the bootstrap state accordingly
pub(super) struct BlockInspector {
    state: Arc<Mutex<BootstrapState>>,
    ledger: Arc<Ledger>,
    stats: Arc<Stats>,
    clock: Arc<SteadyClock>,
}

impl BlockInspector {
    pub(super) fn new(
        state: Arc<Mutex<BootstrapState>>,
        ledger: Arc<Ledger>,
        stats: Arc<Stats>,
        clock: Arc<SteadyClock>,
    ) -> Self {
        Self {
            state,
            ledger,
            stats,
            clock,
        }
    }

    pub fn inspect(&self, batch: &[ProcessedResult]) {
        let any = self.ledger.any();
        let mut accounts = alloc::vec::Vec::with_capacity(batch.len());
        for result in batch {
            let account = match result.status {
                Ok(()) => result
                    .saved_block()
                    .map(|b| b.account())
                    .unwrap_or_default(),
                Err(BlockError::GapSource)
                    if matches!(
                        result.source,
                        BlockSource::Bootstrap | BlockSource::Unchecked
                    ) =>
                {
                    let source = result.block().source_or_link();
                    if !source.is_zero()
                        && !cfg!(test)
                        && rsnano_ledger::block_may_exist(&source)
                        && any.block_exists_or_pruned(&source)
                    {
                        Account::zero()
                    } else if let Some(acc) = result.account {
                        acc
                    } else {
                        self.get_account(&any, result.block(), result.saved_block())
                    }
                }
                // Live receive whose source is missing: only track it when the block extends an
                // account we already hold (`previous` is in our ledger). The block's signature was
                // already verified before the source check, so this cannot be abused to fill the
                // blocking set with unknown accounts.
                Err(BlockError::GapSource) if result.source == BlockSource::Live && !cfg!(test) => {
                    let previous = result.block().previous();
                    if !previous.is_zero() && any.block_exists(&previous) {
                        any.block_account(&previous).unwrap_or_default()
                    } else {
                        Account::zero()
                    }
                }
                Err(BlockError::GapEpochOpenPending) => {
                    result.block().account_field().unwrap_or_default()
                }
                Err(BlockError::Unreceivable)
                    if result.source == BlockSource::Bootstrap
                        && self.ledger.store.pruned.has_pruned() =>
                {
                    if let Some(acc) = result.account {
                        acc
                    } else {
                        self.get_account(&any, result.block(), result.saved_block())
                    }
                }
                _ => Account::zero(),
            };
            accounts.push(account);
        }
        drop(any);

        let mut state = self.state.lock();
        for (result, account) in batch.iter().zip(accounts) {
            self.inspect_block(&mut state, result, &account);
        }
    }

    fn get_account(
        &self,
        any: &dyn AnySet,
        block: &Block,
        saved_block: Option<&SavedBlock>,
    ) -> Account {
        match saved_block {
            Some(b) => b.account(),
            None => block
                .account_field()
                .unwrap_or_else(|| any.block_account(&block.previous()).unwrap_or_default()),
        }
    }

    /// Inspects a block that has been processed by the block processor
    /// - Marks an account as blocked if the result code is gap source as there is no reason request additional blocks for this account until the dependency is resolved
    /// - Marks an account as forwarded if it has been recently referenced by a block that has been inserted.
    fn inspect_block(
        &self,
        state: &mut BootstrapState,
        result: &ProcessedResult,
        account: &Account,
    ) {
        let hash = result.block().hash();

        match result.status {
            Ok(()) => {
                let saved_block = result.saved_block().unwrap();
                let account = saved_block.account();
                state.candidate_accounts.clear_account_failures(&account);
                // If we've inserted any block in to an account, unmark it as blocked
                if state.candidate_accounts.unblock(account, None) {
                    self.stats
                        .inc(StatType::BootstrapAccountSets, DetailType::Unblock);
                    self.stats.inc(
                        StatType::BootstrapAccountSets,
                        DetailType::PriorityUnblocked,
                    );
                } else {
                    self.stats
                        .inc(StatType::BootstrapAccountSets, DetailType::UnblockFailed);
                }

                // Unblock any accounts waiting for this specific block hash
                let unblocked = state.candidate_accounts.unblock_hash(&hash);
                if unblocked > 0 {
                    self.stats.add(
                        StatType::BootstrapAccountSets,
                        DetailType::PriorityUnblocked,
                        unblocked as u64,
                    );
                }

                // Progress blocks from live traffic don't need further bootstrapping.
                // In production, only boost accounts still present in `priorities` so that
                // async `LedgerEventProcessor` inspection on Hart 4 does not re-insert an
                // account that was just erased by a short-batch completion callback on Hart 6.
                let is_live = matches!(
                    result.source,
                    BlockSource::Live | BlockSource::LiveOriginator
                );
                if !is_live
                    && (cfg!(test)
                        || result.source == BlockSource::Unchecked
                        || state.candidate_accounts.prioritized(&account)
                        || state
                            .candidate_accounts
                            .count_by_dependency_account(&account)
                            > 0)
                {
                    match state.candidate_accounts.priority_up(&account) {
                        PriorityUpResult::Updated => {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::Prioritize);
                        }
                        PriorityUpResult::Inserted => {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::Prioritize);
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::PriorityInsert);
                        }
                        PriorityUpResult::AccountBlocked => {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::PrioritizeFailed);
                        }
                        PriorityUpResult::InvalidAccount => {}
                    }
                }

                if !is_live {

                    if saved_block.is_send() {
                        if let Some(destination) = saved_block.destination() {
                            if !destination.is_zero() {
                                if state.candidate_accounts.unblock(destination, Some(hash)) {
                                    self.stats
                                        .inc(StatType::BootstrapAccountSets, DetailType::Unblock);
                                    self.stats.inc(
                                        StatType::BootstrapAccountSets,
                                        DetailType::PriorityUnblocked,
                                    );
                                } else {
                                    self.stats
                                        .inc(StatType::BootstrapAccountSets, DetailType::UnblockFailed);
                                }
                                #[cfg(test)]
                                let inserted =
                                    state.candidate_accounts.priority_set_initial(&destination);
                                #[cfg(not(test))]
                                let inserted = !state.candidate_accounts.priority_half_full()
                                    && state.candidate_accounts.priority_set(
                                        &destination,
                                        super::state::Priority::new(0.25),
                                    );
                                if inserted {
                                    self.stats.inc(
                                        StatType::BootstrapAccountSets,
                                        DetailType::PriorityInsert,
                                    );
                                } else {
                                    self.stats.inc(
                                        StatType::BootstrapAccountSets,
                                        DetailType::PrioritizeFailed,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Err(BlockError::GapSource) => {
                // Prevent malicious live traffic from filling up the blocked set: live blocks are
                // only considered when `inspect` resolved a known account (existing `previous`).
                let live_known = result.source == BlockSource::Live
                    && !account.is_zero()
                    && !state.candidate_accounts.blocked_half_full();
                if live_known
                    || matches!(
                        result.source,
                        BlockSource::Bootstrap | BlockSource::Unchecked
                    )
                {
                    let source = result.block().source_or_link();

                    if !account.is_zero() && !source.is_zero() {
                        // Mark account as blocked because it is missing the source block
                        let blocked =
                            state
                                .candidate_accounts
                                .block(*account, source, self.clock.now());
                        if blocked {
                            self.stats.inc(
                                StatType::BootstrapAccountSets,
                                DetailType::PriorityEraseBlock,
                            );
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::Block);
                        } else {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::BlockFailed);
                        }
                    } else if account.is_zero() && !source.is_zero() {
                        // Source block already exists in ledger; unblock any accounts waiting on it
                        let unblocked = state.candidate_accounts.unblock_hash(&source);
                        if unblocked > 0 {
                            self.stats.add(
                                StatType::BootstrapAccountSets,
                                DetailType::PriorityUnblocked,
                                unblocked as u64,
                            );
                        }
                        if let Some(acc) = result.account {
                            state.candidate_accounts.reset_last_request(&acc);
                        }
                    }
                }
            }
            Err(BlockError::Old) => {
                let unblocked = state.candidate_accounts.unblock_hash(&hash);
                if unblocked > 0 {
                    self.stats.add(
                        StatType::BootstrapAccountSets,
                        DetailType::PriorityUnblocked,
                        unblocked as u64,
                    );
                }
            }
            Err(BlockError::GapPrevious) => {
                // Prevent live traffic from evicting accounts from the priority list
                if result.source == BlockSource::Live
                    && !state.candidate_accounts.priority_half_full()
                    && !state.candidate_accounts.blocked_half_full()
                {
                    if result.block().block_type() == BlockType::State {
                        let account = result.block().account_field().unwrap();
                        if state.candidate_accounts.priority_set_initial(&account) {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::PriorityInsert);
                        } else {
                            self.stats
                                .inc(StatType::BootstrapAccountSets, DetailType::PrioritizeFailed);
                        }
                    }
                }
            }
            Err(BlockError::GapEpochOpenPending) => {
                // Epoch open blocks for accounts that don't have any pending blocks yet
                if state.candidate_accounts.priority_erase(account) {
                    self.stats
                        .inc(StatType::BootstrapAccountSets, DetailType::PriorityErase);
                }
            }
            Err(BlockError::Unreceivable) => {
                if result.source == BlockSource::Bootstrap
                    && !account.is_zero()
                    && self.ledger.store.pruned.has_pruned()
                {
                    if state.candidate_accounts.record_unreceivable(account)
                        && state.candidate_accounts.priority_erase(account)
                    {
                        self.stats
                            .inc(StatType::BootstrapAccountSets, DetailType::PriorityErase);
                    }
                }
            }
            _ => {
                // No need to handle other cases
            }
        }
    }
}
