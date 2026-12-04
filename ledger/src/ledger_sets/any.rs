use alloc::vec::Vec;
use core::ops::RangeBounds;

use rsnano_core::{
    block_priority, utils::BlockPriority, Account, AccountInfo, Amount, Block, BlockHash,
    DependentBlocks, DetailedBlock, PendingInfo, PendingKey, PublicKey, QualifiedRoot, Root,
    SavedBlock,
};
use rsnano_ledger_store::{BtreePendingStore, BtreeStore};

use super::{BorrowingConfirmedSet, ConfirmedSet, LedgerSet};
use crate::{DependentBlocksFinder, LedgerConstants, RepresentativeBlockFinder};

pub trait AnySet: LedgerSet {
    fn should_refresh(&self) -> bool;
    fn block_exists_or_pruned(&self, hash: &BlockHash) -> bool;
    fn get_block(&self, hash: &BlockHash) -> Option<SavedBlock>;
    fn receivable_exists(&self, account: Account) -> bool;
    fn confirmed(&self) -> BorrowingConfirmedSet<'_>;

    fn block_balance(&self, hash: &BlockHash) -> Option<Amount> {
        if hash.is_zero() {
            return None;
        }

        self.get_block(hash).map(|b| b.balance())
    }

    fn dependent_blocks(&self, block: &SavedBlock) -> DependentBlocks;
    fn dependents_confirmed(&self, block: &SavedBlock) -> bool;
    fn dependents_confirmed_for_unsaved_block(&self, block: &Block) -> bool;
    fn block_successor(&self, hash: &BlockHash) -> Option<BlockHash>;
    fn block_successor_by_qualified_root(&self, root: &QualifiedRoot) -> Option<BlockHash>;

    fn block_priority(&self, block: &SavedBlock) -> BlockPriority;

    fn previous_block(&self, block: &SavedBlock) -> Option<SavedBlock>;
    fn get_pending(&self, key: &PendingKey) -> Option<PendingInfo>;
    fn account_head(&self, account: &Account) -> Option<BlockHash>;
    fn block_account(&self, hash: &BlockHash) -> Option<Account>;

    fn representative_block_hash(&self, hash: &BlockHash) -> BlockHash;

    fn find_receive_block_by_send_hash(
        &self,
        destination: &Account,
        send_block_hash: &BlockHash,
    ) -> Option<SavedBlock>;

    fn linked_account(&self, block: &SavedBlock) -> Option<Account>;

    fn block_amount(&self, hash: &BlockHash) -> Option<Amount>;
    fn block_amount_for(&self, block: &SavedBlock) -> Option<Amount>;
    fn detailed_block(&self, hash: &BlockHash) -> Option<DetailedBlock>;

    fn receivable_upper_bound(&self, account: Account) -> AnyReceivableIterator;
    fn receivable_lower_bound(&self, account: Account) -> AnyReceivableIterator;
    fn account_receivable_upper_bound(
        &self,
        account: Account,
        hash: BlockHash,
    ) -> AnyReceivableIterator;

    fn get_final_vote(&self, root: &QualifiedRoot) -> Option<BlockHash>;
}

/// All blocks - either confirmed or unconfirmed
pub struct OwningAnySet<'a> {
    store: &'a BtreeStore,
    constants: &'a LedgerConstants,
}

impl<'a> OwningAnySet<'a> {
    pub(crate) fn new(store: &'a BtreeStore, constants: &'a LedgerConstants) -> Self {
        Self { store, constants }
    }

    fn borrowing_set(&'a self) -> BorrowingAnySet<'a> {
        BorrowingAnySet {
            store: self.store,
            tx: &(),
            constants: self.constants,
        }
    }

    #[inline(always)]
    pub fn has_pruned(&self) -> bool {
        self.store.pruned.has_pruned()
    }

    pub fn collect_frontiers(&self, start: Account, count: usize) -> Vec<rsnano_core::Frontier> {
        let mut result = Vec::with_capacity(count);
        if count == 0 {
            return result;
        }
        self.store.account.for_each_while(start, |acc, info| {
            result.push(rsnano_core::Frontier::new(acc, info.head));
            result.len() < count
        });
        result
    }

    /// If `account` is missing from `TABLE_ACCOUNTS` (lost row from snapshot copy) and
    /// `frontier_hash` already exists in local `TABLE_BLOCKS`, rebuilds `account`'s record
    /// and confirmation height from the local block chain and returns `true`.
    pub fn try_heal_missing_account(&self, account: &Account, frontier_hash: BlockHash) -> bool {
        if frontier_hash.is_zero() || !self.store.block.exists(&frontier_hash) {
            return false;
        }
        if self.store.account.get(account).is_some() {
            return true;
        }
        let mut tip_hash = frontier_hash;
        for _ in 0..4096 {
            if let Some(succ) = self.store.successors.get(&tip_hash) {
                if !succ.is_zero() && succ != tip_hash && self.store.block.exists(&succ) {
                    tip_hash = succ;
                    continue;
                }
            }
            break;
        }
        let Some(tip) = self.store.block.get(&tip_hash) else {
            return false;
        };
        if tip.account() != *account {
            return false;
        }
        let open_block = {
            let mut curr = tip.clone();
            for _ in 0..256 {
                if curr.previous().is_zero() || curr.height() <= 1 {
                    break;
                }
                let Some(prev) = self.store.block.get(&curr.previous()) else {
                    break;
                };
                curr = prev;
            }
            curr.hash()
        };
        let rep = tip.representative_field().unwrap_or_default();
        let healed = AccountInfo {
            head: tip.hash(),
            representative: rep,
            open_block,
            balance: tip.balance(),
            modified: tip.timestamp().into(),
            block_count: tip.height(),
            epoch: tip.epoch(),
        };
        self.store.account.put(account, &healed);
        self.store
            .cache
            .account_count
            .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        let old_conf_h = self
            .store
            .confirmation_height
            .get(account)
            .map(|c| c.height)
            .unwrap_or(0);
        if healed.block_count > old_conf_h {
            self.store.confirmation_height.put(
                account,
                &rsnano_core::ConfirmationHeightInfo::new(healed.block_count, healed.head),
            );
            self.store.cache.confirmed_count.fetch_add(
                healed.block_count - old_conf_h,
                core::sync::atomic::Ordering::SeqCst,
            );
        }
        true
    }

    pub fn accounts_range(
        &'a self,
        range: impl RangeBounds<Account> + 'static,
    ) -> AccountRangeIterator<'a> {
        use core::ops::Bound::*;
        let next_start = match range.start_bound() {
            Included(a) => Some(*a),
            Excluded(a) => a.inc(),
            Unbounded => Some(Account::zero()),
        };
        let end_bound = match range.end_bound() {
            Included(a) => Included(*a),
            Excluded(a) => Excluded(*a),
            Unbounded => Unbounded,
        };
        AccountRangeIterator {
            store: self.store,
            next_start,
            end_bound,
            batch: Vec::new(),
            index: 0,
        }
    }

    pub fn iter_account_range(
        &'a self,
        range: impl RangeBounds<Account> + 'static,
    ) -> impl Iterator<Item = (Account, AccountInfo)> + 'a {
        self.accounts_range(range)
    }

    pub fn iter_pending_range(
        &'a self,
        range: impl RangeBounds<PendingKey> + 'static,
    ) -> PendingRangeIterator<'a> {
        use core::ops::Bound::*;
        let start = match range.start_bound() {
            Included(k) => *k,
            Excluded(k) => *k,
            Unbounded => PendingKey::new(Account::zero(), BlockHash::zero()),
        };
        let end_bound = match range.end_bound() {
            Included(k) => Included(*k),
            Excluded(k) => Excluded(*k),
            Unbounded => Unbounded,
        };
        PendingRangeIterator {
            store: self.store,
            next_start: Some(start),
            end_bound,
            batch: Vec::new(),
            index: 0,
        }
    }

    pub fn iter_accounts(&'a self) -> AccountRangeIterator<'a> {
        self.accounts_range(Account::zero()..)
    }

    pub fn random_blocks(&self, count: usize) -> Vec<SavedBlock> {
        let total = self.store.block.count();
        if total == 0 || count == 0 {
            return Vec::new();
        }

        static RANDOM_SEED: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15);
        let mut s = RANDOM_SEED
            .fetch_add(0x9E37_79B9_7F4A_7C15, core::sync::atomic::Ordering::Relaxed)
            ^ kernel_common::clint::mtime();
        let mut hash_bytes = [0u8; 32];
        for chunk in hash_bytes.chunks_exact_mut(8) {
            s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z = z ^ (z >> 31);
            chunk.copy_from_slice(&z.to_le_bytes());
        }
        let start_hash = BlockHash::from_bytes(hash_bytes);
        self.store.block.random_blocks(start_hash, count)
    }

    pub fn latest_root(&self, account: &Account) -> Root {
        match self.get_account(account) {
            Some(info) => info.head.into(),
            None => account.into(),
        }
    }

    pub fn weight_exact(&self, representative: PublicKey) -> Amount {
        self.store
            .rep_weight
            .get(&(), &representative)
            .unwrap_or_default()
    }

    pub fn refresh_if_needed(&mut self) {}
}

impl<'a> LedgerSet for OwningAnySet<'a> {
    fn block_exists(&self, hash: &BlockHash) -> bool {
        self.borrowing_set().block_exists(hash)
    }

    fn account_receivable(&self, account: &Account) -> Amount {
        self.borrowing_set().account_receivable(account)
    }

    fn account_balance(&self, account: &Account) -> Amount {
        self.borrowing_set().account_balance(account)
    }

    fn get_account(&self, account: &Account) -> Option<AccountInfo> {
        self.borrowing_set().get_account(account)
    }
}

impl<'a> AnySet for OwningAnySet<'a> {
    fn should_refresh(&self) -> bool {
        false
    }
    fn block_exists_or_pruned(&self, hash: &BlockHash) -> bool {
        self.borrowing_set().block_exists_or_pruned(hash)
    }

    fn get_block(&self, hash: &BlockHash) -> Option<SavedBlock> {
        self.borrowing_set().get_block(hash)
    }

    fn confirmed(&self) -> BorrowingConfirmedSet<'_> {
        BorrowingConfirmedSet::new(self.store, &())
    }

    fn dependent_blocks(&self, block: &SavedBlock) -> DependentBlocks {
        self.borrowing_set().dependent_blocks(block)
    }

    fn dependents_confirmed(&self, block: &SavedBlock) -> bool {
        self.borrowing_set().dependents_confirmed(block)
    }

    fn dependents_confirmed_for_unsaved_block(&self, block: &Block) -> bool {
        self.borrowing_set()
            .dependents_confirmed_for_unsaved_block(block)
    }

    fn block_successor(&self, hash: &BlockHash) -> Option<BlockHash> {
        self.borrowing_set().block_successor(hash)
    }

    fn block_successor_by_qualified_root(&self, root: &QualifiedRoot) -> Option<BlockHash> {
        self.borrowing_set().block_successor_by_qualified_root(root)
    }

    fn block_priority(&self, block: &SavedBlock) -> BlockPriority {
        self.borrowing_set().block_priority(block)
    }

    fn previous_block(&self, block: &SavedBlock) -> Option<SavedBlock> {
        self.borrowing_set().previous_block(block)
    }

    fn receivable_exists(&self, account: Account) -> bool {
        self.borrowing_set().receivable_exists(account)
    }

    fn get_pending(&self, key: &PendingKey) -> Option<PendingInfo> {
        self.borrowing_set().get_pending(key)
    }

    fn account_head(&self, account: &Account) -> Option<BlockHash> {
        self.borrowing_set().account_head(account)
    }

    fn block_account(&self, hash: &BlockHash) -> Option<Account> {
        self.borrowing_set().block_account(hash)
    }

    fn representative_block_hash(&self, hash: &BlockHash) -> BlockHash {
        self.borrowing_set().representative_block_hash(hash)
    }

    fn find_receive_block_by_send_hash(
        &self,
        destination: &Account,
        send_block_hash: &BlockHash,
    ) -> Option<SavedBlock> {
        self.borrowing_set()
            .find_receive_block_by_send_hash(destination, send_block_hash)
    }

    fn linked_account(&self, block: &SavedBlock) -> Option<Account> {
        if block.is_send() {
            Some(block.destination_or_link())
        } else if block.is_receive() {
            self.block_account(&block.source_or_link())
        } else {
            None
        }
    }

    fn block_amount(&self, hash: &BlockHash) -> Option<Amount> {
        let block = self.get_block(hash)?;
        self.block_amount_for(&block)
    }

    fn block_amount_for(&self, block: &SavedBlock) -> Option<Amount> {
        let block_balance = block.balance();
        if block.previous().is_zero() {
            Some(block_balance)
        } else {
            let previous_balance = self.block_balance(&block.previous())?;
            if block_balance > previous_balance {
                Some(block_balance - previous_balance)
            } else {
                Some(previous_balance - block_balance)
            }
        }
    }

    fn detailed_block(&self, hash: &BlockHash) -> Option<DetailedBlock> {
        let block = self.get_block(hash)?;
        let amount = self.block_amount_for(&block);
        let confirmed = self.confirmed().block_exists_or_pruned(hash);
        Some(DetailedBlock {
            block,
            amount,
            confirmed,
        })
    }

    fn receivable_upper_bound(&self, account: Account) -> AnyReceivableIterator {
        self.borrowing_set().receivable_upper_bound(account)
    }

    fn receivable_lower_bound(&self, account: Account) -> AnyReceivableIterator {
        self.borrowing_set().receivable_lower_bound(account)
    }

    fn account_receivable_upper_bound(
        &self,
        account: Account,
        hash: BlockHash,
    ) -> AnyReceivableIterator {
        self.borrowing_set()
            .account_receivable_upper_bound(account, hash)
    }

    fn get_final_vote(&self, root: &QualifiedRoot) -> Option<BlockHash> {
        self.borrowing_set().get_final_vote(root)
    }
}

pub(crate) struct BorrowingAnySet<'a> {
    pub constants: &'a LedgerConstants,
    pub store: &'a BtreeStore,
    pub tx: &'a (),
}

impl<'a> BorrowingAnySet<'a> {
    fn dependent_blocks_for_unsaved_block(&self, block: &Block) -> DependentBlocks {
        DependentBlocksFinder::new(self, &self.constants)
            .find_dependent_blocks_for_unsaved_block(block)
    }
}

impl<'a> LedgerSet for BorrowingAnySet<'a> {
    fn block_exists(&self, hash: &BlockHash) -> bool {
        if hash.is_zero() {
            return false;
        }
        self.store.block.exists(hash)
    }

    fn account_receivable(&self, account: &Account) -> Amount {
        let mut result = Amount::zero();

        for (_, info) in self.account_receivable_upper_bound(*account, BlockHash::zero()) {
            result += info.amount;
        }

        result
    }

    fn account_balance(&self, account: &Account) -> Amount {
        let Some(head) = self.account_head(account) else {
            return Amount::zero();
        };

        self.get_block(&head)
            .map(|b| b.balance())
            .unwrap_or_default()
    }

    fn get_account(&self, account: &Account) -> Option<AccountInfo> {
        self.store.account.get(account)
    }
}

impl<'a> AnySet for BorrowingAnySet<'a> {
    fn get_block(&self, hash: &BlockHash) -> Option<SavedBlock> {
        if hash.is_zero() {
            return None;
        }
        self.store.block.get(hash)
    }

    fn block_exists_or_pruned(&self, hash: &BlockHash) -> bool {
        if hash.is_zero() {
            return false;
        }
        if self.store.pruned.exists(hash) {
            true
        } else {
            self.block_exists(hash)
        }
    }

    fn receivable_exists(&self, account: Account) -> bool {
        self.store.pending.exists_for_account(&account)
    }

    fn confirmed(&self) -> BorrowingConfirmedSet<'_> {
        BorrowingConfirmedSet::new(self.store, self.tx)
    }

    fn dependents_confirmed_for_unsaved_block(&self, block: &Block) -> bool {
        self.dependent_blocks_for_unsaved_block(block)
            .iter()
            .all(|hash| self.confirmed().block_exists_or_pruned(hash))
    }

    fn dependents_confirmed(&self, block: &SavedBlock) -> bool {
        let dependents = self.dependent_blocks(block);
        for hash in dependents.iter() {
            if !hash.is_zero() && !self.confirmed().block_exists_or_pruned(hash) {
                tracing::debug!(
                    "dependents_confirmed: block {} dependent {} NOT confirmed",
                    block.hash(),
                    hash
                );
                return false;
            }
        }
        true
    }

    fn dependent_blocks(&self, block: &SavedBlock) -> DependentBlocks {
        DependentBlocksFinder::new(self, self.constants).find_dependent_blocks(block)
    }

    fn should_refresh(&self) -> bool {
        false
    }

    fn block_successor(&self, hash: &BlockHash) -> Option<BlockHash> {
        self.block_successor_by_qualified_root(&QualifiedRoot::new(hash.into(), *hash))
    }

    fn block_successor_by_qualified_root(&self, root: &QualifiedRoot) -> Option<BlockHash> {
        if !root.previous.is_zero() {
            self.store.successors.get(&root.previous)
        } else {
            self.get_account(&root.root.into()).map(|i| i.open_block)
        }
    }

    fn block_priority(&self, block: &SavedBlock) -> BlockPriority {
        let previous_block = self.previous_block(block);
        block_priority(block, previous_block.as_ref())
    }

    fn previous_block(&self, block: &SavedBlock) -> Option<SavedBlock> {
        if block.previous().is_zero() {
            None
        } else {
            self.get_block(&block.previous())
        }
    }

    fn get_pending(&self, key: &PendingKey) -> Option<PendingInfo> {
        self.store.pending.get(key)
    }

    fn account_head(&self, account: &Account) -> Option<BlockHash> {
        self.get_account(account).map(|i| i.head)
    }

    fn block_account(&self, hash: &BlockHash) -> Option<Account> {
        self.get_block(hash).map(|b| b.account())
    }

    /// Returns the latest block with representative information
    fn representative_block_hash(&self, hash: &BlockHash) -> BlockHash {
        let hash = RepresentativeBlockFinder::new(self.store).find_rep_block(*hash);
        debug_assert!(hash.is_zero() || self.store.block.exists(&hash));
        hash
    }

    fn find_receive_block_by_send_hash(
        &self,
        destination: &Account,
        send_block_hash: &BlockHash,
    ) -> Option<SavedBlock> {
        let info = self.confirmed().get_conf_info(destination)?;
        let mut possible_receive_block = self.get_block(&info.frontier);

        while let Some(current) = possible_receive_block {
            if current.is_receive() && Some(*send_block_hash) == current.source() {
                return Some(current);
            }

            possible_receive_block = self.get_block(&current.previous());
        }

        None
    }

    fn linked_account(&self, block: &SavedBlock) -> Option<Account> {
        if block.is_send() {
            Some(block.destination_or_link())
        } else if block.is_receive() {
            self.block_account(&block.source_or_link())
        } else {
            None
        }
    }

    fn block_amount(&self, hash: &BlockHash) -> Option<Amount> {
        let block = self.get_block(hash)?;
        self.block_amount_for(&block)
    }

    fn block_amount_for(&self, block: &SavedBlock) -> Option<Amount> {
        let block_balance = block.balance();
        if block.previous().is_zero() {
            Some(block_balance)
        } else {
            let previous_balance = self.block_balance(&block.previous())?;
            if block_balance > previous_balance {
                Some(block_balance - previous_balance)
            } else {
                Some(previous_balance - block_balance)
            }
        }
    }

    fn detailed_block(&self, hash: &BlockHash) -> Option<DetailedBlock> {
        let block = self.get_block(hash)?;
        let amount = self.block_amount_for(&block);
        let confirmed = self.confirmed().block_exists_or_pruned(hash);
        Some(DetailedBlock {
            block,
            amount,
            confirmed,
        })
    }

    fn receivable_upper_bound(&self, account: Account) -> AnyReceivableIterator {
        match account.inc() {
            None => AnyReceivableIterator::new(&self.store.pending, Default::default(), None, None),
            Some(account) => AnyReceivableIterator::new(
                &self.store.pending,
                account,
                None,
                Some(BlockHash::zero()),
            ),
        }
    }

    fn receivable_lower_bound(&self, account: Account) -> AnyReceivableIterator {
        AnyReceivableIterator::new(&self.store.pending, account, None, Some(BlockHash::zero()))
    }

    fn account_receivable_upper_bound(
        &self,
        account: Account,
        hash: BlockHash,
    ) -> AnyReceivableIterator {
        AnyReceivableIterator::new(&self.store.pending, account, Some(account), hash.inc())
    }

    fn get_final_vote(&self, root: &QualifiedRoot) -> Option<BlockHash> {
        self.store.final_vote.get(&root.root)
    }
}

pub struct AnyReceivableIterator {
    returned_account: Option<Account>,
    items: Vec<(PendingKey, PendingInfo)>,
    index: usize,
}

impl AnyReceivableIterator {
    pub fn new(
        pending: &BtreePendingStore,
        requested_account: Account,
        returned_account: Option<Account>,
        _next_hash: Option<BlockHash>,
    ) -> Self {
        let items = if let Some(acc) = returned_account {
             pending.iter_for_account(&acc)
        } else if !requested_account.is_zero() {
             pending.iter_for_account(&requested_account)
        } else {
             pending.iter()
        };

        Self {
            returned_account,
            items,
            index: 0,
        }
    }
}

impl Iterator for AnyReceivableIterator {
    type Item = (PendingKey, PendingInfo);

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.items.len() {
            return None;
        }
        let (key, info) = &self.items[self.index];
        self.index += 1;

        match self.returned_account {
            Some(acc) => {
                if acc == key.receiving_account {
                    Some((key.clone(), info.clone()))
                } else {
                    None
                }
            }
            None => {
                self.returned_account = Some(key.receiving_account);
                Some((key.clone(), info.clone()))
            }
        }
    }
}

pub struct AccountRangeIterator<'a> {
    store: &'a BtreeStore,
    next_start: Option<Account>,
    end_bound: core::ops::Bound<Account>,
    batch: Vec<(Account, AccountInfo)>,
    index: usize,
}

impl<'a> Iterator for AccountRangeIterator<'a> {
    type Item = (Account, AccountInfo);

    fn next(&mut self) -> Option<Self::Item> {
        const BATCH_SIZE: usize = 64;
        if self.index >= self.batch.len() {
            let start = self.next_start.take()?;
            self.batch.clear();
            if self.batch.capacity() < BATCH_SIZE {
                self.batch.reserve(BATCH_SIZE);
            }
            self.index = 0;
            let end_bound = self.end_bound;
            let mut next_after_batch = None;
            self.store.account.for_each_while(start, |acc, info| {
                let in_range = match end_bound {
                    core::ops::Bound::Included(end) => acc <= end,
                    core::ops::Bound::Excluded(end) => acc < end,
                    core::ops::Bound::Unbounded => true,
                };
                if !in_range {
                    return false;
                }
                self.batch.push((acc, info));
                if self.batch.len() >= BATCH_SIZE {
                    next_after_batch = acc.inc();
                    return false;
                }
                true
            });
            self.next_start = next_after_batch;
            if self.batch.is_empty() {
                return None;
            }
        }
        let item = self.batch[self.index].clone();
        self.index += 1;
        Some(item)
    }
}

pub struct PendingRangeIterator<'a> {
    store: &'a BtreeStore,
    next_start: Option<PendingKey>,
    end_bound: core::ops::Bound<PendingKey>,
    batch: Vec<(PendingKey, PendingInfo)>,
    index: usize,
}

impl<'a> Iterator for PendingRangeIterator<'a> {
    type Item = (PendingKey, PendingInfo);

    fn next(&mut self) -> Option<Self::Item> {
        const BATCH_SIZE: usize = 16;
        const MAX_DUP_STEPS: usize = 16;
        while self.index >= self.batch.len() {
            let start = self.next_start.take()?;
            self.batch.clear();
            if self.batch.capacity() < BATCH_SIZE {
                self.batch.reserve(BATCH_SIZE);
            }
            self.index = 0;
            let end_bound = self.end_bound;
            let mut next_after_batch = None;
            let mut dup_steps = 0usize;
            self.store.pending.for_each_from_while(start, |key, info| {
                let in_range = match end_bound {
                    core::ops::Bound::Included(end) => key <= end,
                    core::ops::Bound::Excluded(end) => key < end,
                    core::ops::Bound::Unbounded => true,
                };
                if !in_range {
                    return false;
                }
                let last_acc = self.batch.last().map(|(k, _)| k.receiving_account);
                if last_acc != Some(key.receiving_account) {
                    self.batch.push((key, info));
                    dup_steps = 0;
                    if self.batch.len() >= BATCH_SIZE {
                        next_after_batch = key
                            .receiving_account
                            .inc()
                            .map(|next_acc| PendingKey::new(next_acc, BlockHash::zero()));
                        return false;
                    }
                } else {
                    dup_steps += 1;
                    if dup_steps >= MAX_DUP_STEPS {
                        next_after_batch = key
                            .receiving_account
                            .inc()
                            .map(|next_acc| PendingKey::new(next_acc, BlockHash::zero()));
                        return false;
                    }
                }
                true
            });
            self.next_start = next_after_batch;
            if self.batch.is_empty() && self.next_start.is_none() {
                return None;
            }
        }
        let item = self.batch[self.index].clone();
        self.index += 1;
        Some(item)
    }
}
