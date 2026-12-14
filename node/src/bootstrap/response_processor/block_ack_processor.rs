use alloc::boxed::Box;
use alloc::sync::Arc;
use spin::Mutex;

use rsnano_messages::BlocksAckPayload;
use rsnano_network::ChannelId;
use rsnano_stats::{DetailType, Direction, StatType, Stats};
use rsnano_ledger::Ledger;

use crate::{
    block_processing::{BlockContext, BlockProcessorQueue, BlockSource},
    bootstrap::state::{BootstrapState, PriorityDownResult, RunningQuery, VerifyResult},
};

pub(crate) struct BlockAckProcessor {
    state: Arc<Mutex<BootstrapState>>,
    stats: Arc<Stats>,
    block_processor_queue: Arc<BlockProcessorQueue>,
    #[allow(dead_code)]
    ledger: Arc<Ledger>,
}

impl BlockAckProcessor {
    pub(crate) fn new(
        state: Arc<Mutex<BootstrapState>>,
        stats: Arc<Stats>,
        block_processor_queue: Arc<BlockProcessorQueue>,
        ledger: Arc<Ledger>,
    ) -> Self {
        Self {
            state,
            stats,
            block_processor_queue,
            ledger,
        }
    }

    pub fn process(
        &self,
        query: &RunningQuery,
        response: BlocksAckPayload,
        channel_id: ChannelId,
    ) -> bool {
        self.stats
            .inc(StatType::BootstrapProcess, DetailType::Blocks);

        let t_proc = kernel_common::clint::mtime();
        let mut result = query.verify_blocks(&response);
        #[cfg(not(test))]
        if result == VerifyResult::NothingNew
            && query.query_type == crate::bootstrap::state::QueryType::BlocksByHash
            && response.blocks().len() == 1
            && !query.hash.is_zero()
            && !self.ledger.store.block.exists(&query.hash)
            && !self.ledger.store.pruned.exists(&query.hash)
        {
            result = VerifyResult::Ok;
        }
        #[cfg(not(test))]
        Self::diag_log(query, &response, &result);
        #[cfg(not(test))]
        if !query.account.is_zero()
            && matches!(
                query.query_type,
                crate::bootstrap::state::QueryType::BlocksByHash
                    | crate::bootstrap::state::QueryType::BlocksByAccount
            )
            && self
                .state
                .lock()
                .candidate_accounts
                .count_by_dependency_account(&query.account)
                > 0
        {
            let first = response.blocks().front();
            let first_hash = first.map(|b| b.hash()).unwrap_or_default();
            crate::bootstrap::reply_diag::record_reply(crate::bootstrap::reply_diag::RootReply {
                account: query.account,
                query_type: if query.query_type == crate::bootstrap::state::QueryType::BlocksByHash {
                    1
                } else {
                    2
                },
                start: query.hash,
                requested: query.count.min(0xFFFF) as u16,
                resp_len: response.blocks().len().min(0xFFFF) as u16,
                verify: match result {
                    VerifyResult::Ok => 0,
                    VerifyResult::NothingNew => 1,
                    VerifyResult::Invalid => 2,
                },
                first_hash,
                first_prev: first.map(|b| b.previous()).unwrap_or_default(),
                first_account: first.and_then(|b| b.account_field()).unwrap_or_default(),
                first_exists: !first_hash.is_zero() && self.ledger.store.block.exists(&first_hash),
                submitted: 0xFFFF,
            });
        }
        let ret = match result {
            VerifyResult::Ok => {
                self.process_valid_blocks(query, response, channel_id);
                true
            }
            VerifyResult::NothingNew => {
                self.process_empty_response(query, channel_id);
                true
            }
            VerifyResult::Invalid => {
                self.stats
                    .inc(StatType::BootstrapVerifyBlocks, DetailType::Invalid);
                #[cfg(not(test))]
                if !query.account.is_zero() {
                    let mut guard = self.state.lock();
                    guard.candidate_accounts.priority_down(&query.account);
                    guard.candidate_accounts.reset_last_request(&query.account);
                }
                false
            }
        };
        self.stats.add(
            StatType::BootstrapVerifyBlocks,
            DetailType::ProcessMs,
            (kernel_common::clint::mtime() - t_proc) * 1000 / kernel_common::clint::FREQ,
        );
        ret
    }

    /// Diagnostics: logs the first replies that carry no usable new blocks (empty / start-only /
    /// invalid), so a stuck account can be traced to its peer replies. Samples 1 in 50.
    #[cfg(not(test))]
    fn diag_log(query: &RunningQuery, response: &BlocksAckPayload, result: &VerifyResult) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        use core::sync::atomic::{AtomicUsize, Ordering};
        static LOGGED: AtomicUsize = AtomicUsize::new(0);
        let kind = match result {
            VerifyResult::Ok => return,
            VerifyResult::NothingNew => "nothing_new",
            VerifyResult::Invalid => "invalid",
        };
        if LOGGED.fetch_add(1, Ordering::Relaxed) % 50 != 0 {
            return;
        }
        let qtype = if query.query_type == crate::bootstrap::state::QueryType::BlocksByHash {
            "by_hash"
        } else {
            "by_account"
        };
        let first_hash = response.blocks().front().map(|b| b.hash());
        tracing::debug!(
            "[blkack] {} type={} account={} start={} req_count={} resp_len={} first={:?}",
            kind,
            qtype,
            query.account.encode_account(),
            query.hash,
            query.count,
            response.blocks().len(),
            first_hash
        );
    }

    fn process_valid_blocks(&self, query: &RunningQuery, response: BlocksAckPayload, channel_id: ChannelId) {
        self.stats
            .inc(StatType::BootstrapVerifyBlocks, DetailType::Ok);
        let response_len = response.blocks().len();
        self.stats.add_dir(
            StatType::Bootstrap,
            DetailType::Blocks,
            Direction::In,
            response_len as u64,
        );

        let is_full_batch = response_len >= query.count as usize;
        let mut blocks = response.into_blocks();

        #[cfg(test)]
        let (start_exists, start_in_pruned) = (true, false);
        #[cfg(not(test))]
        let (start_exists, start_in_pruned) = if query.hash.is_zero() {
            (true, false)
        } else if self.ledger.store.block.exists(&query.hash) {
            (true, false)
        } else if self.ledger.store.pruned.exists(&query.hash) {
            (true, true)
        } else {
            (false, false)
        };

        // Avoid re-processing the block we already have
        assert!(blocks.len() >= 1);
        #[cfg(not(test))]
        let mut popped_start_balance = None;
        if start_exists && blocks.front().unwrap().hash() == query.start.into() {
            let front = blocks.pop_front().unwrap();
            #[cfg(not(test))]
            {
                popped_start_balance = front.balance_field();
            }
        }
        if blocks.is_empty() {
            #[cfg(not(test))]
            if !query.account.is_zero() && !query.hash.is_zero() {
                let mut guard = self.state.lock();
                if guard.candidate_accounts.gap_target(&query.account) == Some(query.hash) {
                    guard.candidate_accounts.clear_gap_target(&query.account);
                }
            }
            self.process_empty_response(query, channel_id);
            return;
        }

        let account = query.account;
        #[cfg(not(test))]
        let mut splice_successor: Option<(rsnano_core::BlockHash, rsnano_core::BlockHash)> = None;
        #[cfg(not(test))]
        let mut stopped_at_missing_source = false;
        #[cfg(not(test))]
        let forward_cursor;
        #[cfg(not(test))]
        if !start_exists {
            // Dependency mis-attribution guard: a by-hash reply whose blocks belong to a different
            // account than `query.account` proves the waiters' `dependency_account` is wrong.
            // Healing `query.account` would loop forever (it may be fully synced), so re-point
            // the waiters to the real owner and prioritize it instead.
            if let Some(real) = blocks.front().unwrap().account_field() {
                if !account.is_zero() && !real.is_zero() && real != account {
                    let mut guard = self.state.lock();
                    if !query.hash.is_zero() {
                        guard.candidate_accounts.dependency_update(&query.hash, real);
                    }
                    guard.candidate_accounts.clear_gap_target(&account);
                    guard.candidate_accounts.priority_down(&account);
                    guard.candidate_accounts.reset_last_request(&account);
                    let (ancestor, cycle_acc) =
                        guard.candidate_accounts.resolve_ancestor_or_cycle(&real);
                    if let Some(c) = cycle_acc {
                        guard.candidate_accounts.unblock_cycle_member(c, None);
                    }
                    let target = ancestor.or(cycle_acc).unwrap_or(real);
                    guard.candidate_accounts.priority_set_safe(&target);
                    self.stats.inc(
                        StatType::BootstrapAccountSets,
                        DetailType::DependencyUpdate,
                    );
                    return;
                }
            }
            let first_prev = blocks.front().unwrap().previous();
            if !first_prev.is_zero() && !self.ledger.store.block.exists(&first_prev) {
                if self.ledger.store.pruned.exists(&first_prev) {
                    let mut unfillable_deps = alloc::vec::Vec::new();
                    for b in blocks.iter() {
                        let h = b.hash();
                        if self.ledger.store.block.exists(&h) {
                            break;
                        }
                        if !self.ledger.store.pruned.exists(&h) {
                            unfillable_deps.push(h);
                        }
                    }
                    let forward_start = if !account.is_zero() {
                        self.ledger.find_forward_gap_start(&account, false)
                    } else {
                        rsnano_core::BlockHash::zero()
                    };
                    let mut guard = self.state.lock();
                    if !query.hash.is_zero() {
                        guard.candidate_accounts.mark_dead_dependency(&query.hash);
                    }
                    for h in unfillable_deps {
                        if guard.candidate_accounts.has_dependency(&h) {
                            guard.candidate_accounts.mark_dead_dependency(&h);
                        }
                    }
                    if !account.is_zero() {
                        if !forward_start.is_zero() {
                            guard
                                .candidate_accounts
                                .set_forward_gap_target(account, forward_start);
                            guard.candidate_accounts.reset_last_request(&account);
                            guard.candidate_accounts.priority_set_safe(&account);
                        } else {
                            guard.candidate_accounts.clear_gap_target(&account);
                            guard
                                .candidate_accounts
                                .mark_dead_dependency_account(&account);
                            guard.candidate_accounts.priority_erase(&account);
                        }
                    }
                    return;
                }
                if !account.is_zero() {
                    let has_existing_after = blocks
                        .iter()
                        .skip(1)
                        .any(|b| self.ledger.store.block.exists(&b.hash()));
                    let stepped_back = if has_existing_after || blocks.len() == 1 {
                        let mut guard = self.state.lock();
                        guard.candidate_accounts.set_gap_target(account, first_prev)
                    } else {
                        false
                    };
                    if !stepped_back {
                        // Always exclude `head` here: if `account` has an internal chain gap
                        // wider than 32/64 blocks (`has_existing_after` becomes false once the
                        // 64-block reply no longer reaches the upper edge), walking from
                        // `open_block` locates the exact lower edge of the gap; if no internal
                        // gap exists, `find_forward_gap_start(..., true)` returns zero and we
                        // clear `gap_target` to pull normally from `head`.
                        let forward_start = self
                            .ledger
                            .find_forward_gap_start(&account, true);
                        let fallback_anchor = if forward_start.is_zero() {
                            let conf = self
                                .ledger
                                .store
                                .confirmation_height
                                .get(&account)
                                .map(|c| c.frontier)
                                .filter(|h| !h.is_zero() && self.ledger.store.block.exists(h));
                            conf.or_else(|| {
                                self.ledger
                                    .store
                                    .account
                                    .get(&account)
                                    .map(|i| i.head)
                                    .filter(|h| !h.is_zero() && self.ledger.store.block.exists(h))
                            })
                            .unwrap_or_default()
                        } else {
                            rsnano_core::BlockHash::zero()
                        };
                        let mut guard = self.state.lock();
                        if !forward_start.is_zero() {
                            guard
                                .candidate_accounts
                                .set_forward_gap_target(account, forward_start);
                        } else if !fallback_anchor.is_zero() {
                            // No internal gap: `dep_hash` is ahead of `confirmed_frontier` (or on
                            // the canonical branch past an unconfirmed fork at `head`). Pin
                            // `gap_target = confirmed_frontier` (falling back to `head`) so
                            // `PriorityRequester` pulls forward instead of looping on `dep_hash`
                            // or re-pulling a losing unconfirmed fork.
                            guard
                                .candidate_accounts
                                .set_forward_gap_target(account, fallback_anchor);
                        } else {
                            guard.candidate_accounts.clear_gap_target(&account);
                            guard.candidate_accounts.priority_down(&account);
                        }
                        guard.candidate_accounts.reset_last_request(&account);
                        guard.candidate_accounts.priority_set_safe(&account);
                    } else {
                        let mut guard = self.state.lock();
                        guard.candidate_accounts.reset_last_request(&account);
                        guard.candidate_accounts.priority_set_safe(&account);
                    }
                }
                return;
            } else {
                if !account.is_zero() {
                    let mut guard = self.state.lock();
                    guard.candidate_accounts.clear_gap_target(&account);
                }
                let first_prev_balance = if !first_prev.is_zero() {
                    self.ledger.store.block.get(&first_prev).map(|b| b.balance())
                } else {
                    Some(rsnano_core::Amount::zero())
                };
                let first_missing_source =
                    self.block_missing_source(blocks.front().unwrap(), first_prev_balance);
                let mut prev_balance = blocks.front().unwrap().balance_field();
                let mut keep_len = 1usize;
                let mut last_missing_hash = if first_missing_source {
                    rsnano_core::BlockHash::zero()
                } else {
                    blocks.front().unwrap().hash()
                };
                if !first_missing_source {
                    for b in blocks.iter().skip(1) {
                        let h = b.hash();
                        if self.ledger.store.block.exists(&h) {
                            splice_successor = Some((last_missing_hash, h));
                            break;
                        }
                        if self.block_missing_source(b, prev_balance) {
                            // Keep the receive whose source is missing: the block processor
                            // parks it in `unchecked` (keyed by its source) and reports
                            // `GapSource`, blocking the account without another round-trip.
                            stopped_at_missing_source = true;
                            last_missing_hash = h;
                            keep_len += 1;
                            break;
                        }
                        last_missing_hash = h;
                        prev_balance = b.balance_field();
                        keep_len += 1;
                    }
                }
                while blocks.len() > keep_len {
                    blocks.pop_back();
                }
                forward_cursor = last_missing_hash;
            }
        } else {
            let mut filtered = alloc::collections::VecDeque::with_capacity(blocks.len());
            let mut last_missing_hash = rsnano_core::BlockHash::zero();
            let mut prev_existing_hash = query.hash;
            let mut prev_in_pruned = start_in_pruned;
            let mut need_unpruned_anchor = start_in_pruned;
            let mut existing_deps = alloc::vec::Vec::new();
            let mut unfillable_deps = alloc::vec::Vec::new();
            let mut prev_balance = popped_start_balance;
            while let Some(b) = blocks.pop_front() {
                let h = b.hash();
                let b_bal = b.balance_field();
                let in_blocks = self.ledger.store.block.exists(&h);
                let in_pruned = !in_blocks && self.ledger.store.pruned.exists(&h);
                if in_blocks || in_pruned {
                    if in_blocks && !prev_in_pruned && !prev_existing_hash.is_zero() {
                        if self.ledger.store.successors.get(&prev_existing_hash) != Some(h) {
                            self.ledger.store.successors.put(&prev_existing_hash, &h);
                        }
                    }
                    prev_existing_hash = h;
                    prev_in_pruned = in_pruned;
                    need_unpruned_anchor = in_pruned;
                    if in_blocks && !last_missing_hash.is_zero() && splice_successor.is_none() {
                        splice_successor = Some((last_missing_hash, h));
                    }
                    existing_deps.push(h);
                    prev_balance = b_bal;
                } else if need_unpruned_anchor {
                    unfillable_deps.push(h);
                    prev_balance = b_bal;
                } else if self.block_missing_source(&b, prev_balance) {
                    // Keep the receive whose source is missing (see above): it is validated and
                    // parked in `unchecked`, and the account is blocked in the same pass.
                    if !filtered.is_empty() {
                        stopped_at_missing_source = true;
                    }
                    last_missing_hash = h;
                    filtered.push_back(b);
                    break;
                } else {
                    prev_existing_hash = rsnano_core::BlockHash::zero();
                    prev_in_pruned = false;
                    last_missing_hash = h;
                    prev_balance = b_bal;
                    filtered.push_back(b);
                }
            }
            if !existing_deps.is_empty() || !unfillable_deps.is_empty() {
                let mut guard = self.state.lock();
                for h in existing_deps {
                    if guard.candidate_accounts.has_dependency(&h) {
                        let unblocked = guard.candidate_accounts.unblock_hash(&h);
                        if unblocked > 0 {
                            self.stats.add(
                                StatType::BootstrapAccountSets,
                                DetailType::PriorityUnblocked,
                                unblocked as u64,
                            );
                        }
                    }
                }
                for h in &unfillable_deps {
                    if guard.candidate_accounts.has_dependency(h) {
                        guard.candidate_accounts.mark_dead_dependency(h);
                    }
                }
            }
            if !account.is_zero() && !prev_existing_hash.is_zero() && !prev_in_pruned {
                if self.ledger.store.account.get(&account).is_none() {
                    let _ = self.ledger.heal_account_from_block(
                        &account,
                        prev_existing_hash,
                        None,
                        rsnano_core::utils::UnixMillisTimestamp::now(),
                    );
                }
            }
            forward_cursor = last_missing_hash;
            blocks = filtered;
            if blocks.is_empty() {
                if need_unpruned_anchor && !account.is_zero() {
                    let forward_start = self.ledger.find_forward_gap_start(&account, false);
                    if !forward_start.is_zero() && forward_start != query.hash {
                        let mut guard = self.state.lock();
                        guard
                            .candidate_accounts
                            .set_forward_gap_target(account, forward_start);
                        guard.candidate_accounts.reset_last_request(&account);
                        if guard
                            .candidate_accounts
                            .count_by_dependency_account(&account)
                            > 0
                        {
                            guard.candidate_accounts.priority_set_safe(&account);
                        }
                        return;
                    } else if forward_start.is_zero()
                        && (!is_full_batch || !unfillable_deps.is_empty())
                    {
                        let mut guard = self.state.lock();
                        guard.candidate_accounts.clear_gap_target(&account);
                        guard
                            .candidate_accounts
                            .mark_dead_dependency_account(&account);
                        guard.candidate_accounts.priority_erase(&account);
                        return;
                    }
                }
                if is_full_batch
                    && !account.is_zero()
                    && !prev_existing_hash.is_zero()
                    && prev_existing_hash != query.hash
                {
                    let advanced = if self.ledger.store.pruned.exists(&prev_existing_hash) {
                        self.ledger.find_forward_gap_start(&account, false)
                    } else {
                        self.ledger.advance_existing_chain(prev_existing_hash, 16384)
                    };
                    let next_target = if !advanced.is_zero() {
                        advanced
                    } else {
                        prev_existing_hash
                    };
                    if next_target != query.hash {
                        let mut guard = self.state.lock();
                        guard
                            .candidate_accounts
                            .set_forward_gap_target(account, next_target);
                        guard.candidate_accounts.reset_last_request(&account);
                        if guard
                            .candidate_accounts
                            .count_by_dependency_account(&account)
                            > 0
                        {
                            guard.candidate_accounts.priority_set_safe(&account);
                        }
                        return;
                    }
                }
                if !account.is_zero() {
                    let mut guard = self.state.lock();
                    guard.candidate_accounts.clear_gap_target(&account);
                }
                self.process_empty_response(query, channel_id);
                return;
            }
        }

        let mut batch = alloc::vec::Vec::with_capacity(blocks.len());
        #[cfg(not(test))]
        crate::bootstrap::reply_diag::set_submitted(account, blocks.len());
        while let Some(block) = blocks.pop_front() {
            if blocks.is_empty() {
                // It's the last block submitted for this account chain, reset timestamp to allow more requests
                let stats = self.stats.clone();
                let state = self.state.clone();
                #[cfg(not(test))]
                let ledger = self.ledger.clone();
                #[cfg(not(test))]
                let last_hash = block.hash();
                batch.push(
                    BlockContext::new_with_callback(
                        block,
                        BlockSource::Bootstrap,
                        channel_id,
                        Box::new(move |res| {
                            stats.inc(StatType::Bootstrap, DetailType::TimestampReset);
                            #[cfg(not(test))]
                            {
                                let is_root = state
                                    .lock()
                                    .candidate_accounts
                                    .count_by_dependency_account(&account)
                                    > 0;
                                if is_root {
                                    use rsnano_ledger::BlockError as E;
                                    let code = match &res {
                                        Ok(()) => 0,
                                        Err(E::GapPrevious) => 1,
                                        Err(E::Old) => 2,
                                        Err(E::GapSource) => 3,
                                        Err(E::GapEpochOpenPending) => 4,
                                        Err(E::Unreceivable) => 5,
                                        Err(_) => 9,
                                    };
                                    crate::bootstrap::reply_diag::record_outcome(
                                        crate::bootstrap::reply_diag::RootOutcome {
                                            account,
                                            hash: last_hash,
                                            result: code,
                                        },
                                    );
                                }
                            }
                            #[cfg(test)]
                            {
                                let _ = (res, is_full_batch);
                                let mut guard = state.lock();
                                guard.candidate_accounts.reset_last_request(&account);
                            }
                            #[cfg(not(test))]
                            match res {
                                Ok(()) => {
                                    if let Some((last_missing, existing_succ)) = splice_successor {
                                        ledger.store.successors.put(&last_missing, &existing_succ);
                                    }
                                    let mut guard = state.lock();
                                    if splice_successor.is_some() {
                                        guard.candidate_accounts.clear_gap_target(&account);
                                    } else if (is_full_batch || stopped_at_missing_source)
                                        && !forward_cursor.is_zero()
                                        && !account.is_zero()
                                    {
                                        guard
                                            .candidate_accounts
                                            .set_forward_gap_target(account, forward_cursor);
                                    } else {
                                        guard.candidate_accounts.clear_gap_target(&account);
                                    }
                                    let has_deps = guard
                                        .candidate_accounts
                                        .count_by_dependency_account(&account)
                                        > 0;
                                    if is_full_batch || stopped_at_missing_source || has_deps {
                                        guard.candidate_accounts.reset_last_request(&account);
                                        if has_deps {
                                            guard.candidate_accounts.priority_set_safe(&account);
                                        }
                                    } else {
                                        guard.candidate_accounts.priority_erase(&account);
                                    }
                                }
                                Err(rsnano_ledger::BlockError::GapPrevious) => {
                                    let mut guard = state.lock();
                                    guard.candidate_accounts.priority_down(&account);
                                    guard.candidate_accounts.reset_last_request(&account);
                                }
                                Err(rsnano_ledger::BlockError::Old) => {
                                    let mut guard = state.lock();
                                    guard.candidate_accounts.priority_down(&account);
                                    guard.candidate_accounts.reset_last_request(&account);
                                }
                                Err(rsnano_ledger::BlockError::GapSource)
                                | Err(rsnano_ledger::BlockError::GapEpochOpenPending) => {}
                                Err(rsnano_ledger::BlockError::Unreceivable) => {
                                    let mut guard = state.lock();
                                    guard.candidate_accounts.clear_gap_target(&account);
                                    guard.candidate_accounts.priority_down(&account);
                                    guard.candidate_accounts.reset_last_request(&account);
                                }
                                Err(_) => {
                                    let mut guard = state.lock();
                                    guard.candidate_accounts.priority_down(&account);
                                    guard.candidate_accounts.reset_last_request(&account);
                                }
                            }
                        }),
                    )
                    .with_account(account),
                );
            } else {
                batch.push(
                    BlockContext::new(
                        block,
                        BlockSource::Bootstrap,
                        channel_id,
                    )
                    .with_account(account),
                );
            }
        }
        self.block_processor_queue.push_batch(batch);
    }

    fn process_empty_response(&self, query: &RunningQuery, _channel_id: ChannelId) {
        self.stats
            .inc(StatType::BootstrapVerifyBlocks, DetailType::NothingNew);

        {
            let mut guard = self.state.lock();
            if !query.account.is_zero() {
                guard.candidate_accounts.clear_gap_target(&query.account);
            }
            match guard.candidate_accounts.priority_down(&query.account) {
                PriorityDownResult::Deprioritized => {
                    self.stats
                        .inc(StatType::BootstrapAccountSets, DetailType::Deprioritize);
                }
                PriorityDownResult::Erased => {
                    self.stats
                        .inc(StatType::BootstrapAccountSets, DetailType::Deprioritize);
                    self.stats.inc(
                        StatType::BootstrapAccountSets,
                        DetailType::PriorityEraseThreshold,
                    );
                }
                PriorityDownResult::AccountNotFound => {
                    self.stats.inc(
                        StatType::BootstrapAccountSets,
                        DetailType::DeprioritizeFailed,
                    );
                }
                PriorityDownResult::InvalidAccount => {}
            }

            guard.candidate_accounts.reset_last_request(&query.account);
        }
    }

    #[cfg(not(test))]
    fn block_missing_source(
        &self,
        block: &rsnano_core::Block,
        prev_balance: Option<rsnano_core::Amount>,
    ) -> bool {
        let source: rsnano_core::BlockHash = match block {
            rsnano_core::Block::LegacyReceive(r) => r.source(),
            rsnano_core::Block::LegacyOpen(o) => o.source(),
            rsnano_core::Block::LegacySend(_) | rsnano_core::Block::LegacyChange(_) => {
                return false;
            }
            rsnano_core::Block::State(s) => {
                if s.link().is_zero() || self.ledger.constants.epochs.is_epoch_link(&s.link()) {
                    return false;
                }
                if block.previous().is_zero() {
                    s.link().into()
                } else {
                    let prev_bal = prev_balance.or_else(|| {
                        self.ledger
                            .store
                            .block
                            .get(&block.previous())
                            .map(|pb| pb.balance())
                    });
                    if let Some(prev_bal) = prev_bal {
                        if s.balance() >= prev_bal {
                            s.link().into()
                        } else {
                            return false;
                        }
                    } else {
                        return false;
                    }
                }
            }
        };
        !source.is_zero()
            && !self.ledger.store.block.exists(&source)
            && !self.ledger.store.pruned.exists(&source)
    }
}

#[cfg(test)]
mod tests {
    use rsnano_core::Account;

    use crate::bootstrap::state::QueryType;

    use super::*;

    #[test]
    fn response_doesnt_match_query() {
        let state = Arc::new(Mutex::new(BootstrapState::default()));
        let stats = Arc::new(Stats::default());
        let block_processor_queue = Arc::new(BlockProcessorQueue::default());
        let ledger = Arc::new(Ledger::new_null());
        let processor = BlockAckProcessor::new(state, stats.clone(), block_processor_queue, ledger);

        let query = RunningQuery::new_test_instance();
        let response = BlocksAckPayload::new_test_instance();
        let ok = processor.process(&query, response, ChannelId::from(1));
        assert!(!ok);
        assert_eq!(
            stats.count(
                StatType::BootstrapProcess,
                DetailType::Blocks,
                Direction::In
            ),
            1
        );
        assert_eq!(
            stats.count(
                StatType::BootstrapVerifyBlocks,
                DetailType::Invalid,
                Direction::In
            ),
            1
        );
    }

    #[test]
    fn handle_empty_response() {
        let state = Arc::new(Mutex::new(BootstrapState::default()));
        let stats = Arc::new(Stats::default());
        let block_processor_queue = Arc::new(BlockProcessorQueue::default());
        let ledger = Arc::new(Ledger::new_null());
        let processor = BlockAckProcessor::new(state, stats.clone(), block_processor_queue, ledger);

        let account = Account::from(42);

        let query = RunningQuery {
            query_type: QueryType::BlocksByAccount,
            account,
            ..RunningQuery::new_test_instance()
        };

        let response = BlocksAckPayload::empty();
        let ok = processor.process(&query, response, ChannelId::from(1));
        assert!(ok);
        assert_eq!(
            stats.count(
                StatType::BootstrapProcess,
                DetailType::Blocks,
                Direction::In
            ),
            1
        );
        assert_eq!(
            stats.count(
                StatType::BootstrapVerifyBlocks,
                DetailType::NothingNew,
                Direction::In
            ),
            1
        );
    }
}
