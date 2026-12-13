use core::cmp::min;
use core::time::Duration;
use rsnano_ledger::{AnySet, Ledger};
use super::{
    blocking_container::{BlockingContainer, BlockingEntry},
    priority::Priority,
    priority_container::{ChangePriorityResult, PriorityContainer, PriorityEntry},
    pull_type_decider::PullTypeDecider,
};
use rsnano_core::{utils::ContainerInfo, Account, BlockHash};
use rsnano_nullable_clock::Timestamp;


#[derive(Clone, Debug, PartialEq)]
pub struct CandidateAccountsConfig {
    pub consideration_count: usize,
    pub priorities_max: usize,
    pub blocking_max: usize,
    pub blocking_decay: Duration,
    pub cooldown: Duration,
}

impl Default for CandidateAccountsConfig {
    fn default() -> Self {
        let cooldown = Duration::from_secs(3);
        #[cfg(not(test))]
        let blocking_max = 128 * 1024;
        #[cfg(test)]
        let blocking_max = 64 * 1024;
        #[cfg(not(test))]
        let blocking_decay = Duration::from_secs(60 * 30);
        #[cfg(test)]
        let blocking_decay = Duration::from_secs(60 * 10);
        Self {
            consideration_count: 4,
            priorities_max: 64 * 1024,
            blocking_max,
            blocking_decay,
            cooldown,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PriorityUpResult {
    Inserted,
    Updated,
    InvalidAccount,
    AccountBlocked,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PriorityDownResult {
    Deprioritized,
    Erased,
    AccountNotFound,
    InvalidAccount,
}

/// This struct tracks accounts which are candidates for the next bootstrap request or which are
/// blocked
pub struct CandidateAccounts {
    config: CandidateAccountsConfig,
    priorities: PriorityContainer,
    blocking: BlockingContainer,
    pull_type_decider: PullTypeDecider,
    sync_dep_cursor: Account,
    gap_targets: alloc::collections::BTreeMap<Account, (BlockHash, u16)>,
    /// Diagnostics only: last `block()` rejections as `(account, dependency, reason)`.
    /// reason: 1 = dead dependency, 2 = blocking insert refused, 3 = already blocked
    block_failures: alloc::collections::VecDeque<(Account, BlockHash, u8)>,
}

impl CandidateAccounts {
    pub const PRIORITY_INITIAL: Priority = Priority::new(2.0);
    pub const PRIORITY_INCREASE: Priority = Priority::new(2.0);
    pub const PRIORITY_DIVIDE: f64 = 2.0;
    pub const PRIORITY_MAX: Priority = Priority::new(128.0);
    pub const PRIORITY_CUTOFF: Priority = Priority::new(0.15);
    pub const MAX_FAILS: usize = 3;

    #[allow(dead_code)]
    pub fn set_pull_type_decider(&mut self, decider: PullTypeDecider) {
        self.pull_type_decider = decider;
    }

    pub fn new(config: CandidateAccountsConfig) -> Self {
        Self {
            config,
            priorities: Default::default(),
            blocking: Default::default(),
            #[cfg(not(test))]
            pull_type_decider: PullTypeDecider::new(100),
            #[cfg(test)]
            pull_type_decider: Default::default(),
            sync_dep_cursor: Account::from(1),
            gap_targets: Default::default(),
            block_failures: Default::default(),
        }
    }

    fn record_block_failure(&mut self, account: Account, dependency: BlockHash, reason: u8) {
        if self.block_failures.len() >= 8 {
            self.block_failures.pop_front();
        }
        self.block_failures.push_back((account, dependency, reason));
    }

    /// Diagnostics only: recent `block()` rejections, oldest first.
    pub fn recent_block_failures(&self) -> alloc::vec::Vec<(Account, BlockHash, u8)> {
        self.block_failures.iter().copied().collect()
    }

    /// Diagnostics only: `(dead dependency hashes, dead dependency accounts)`.
    pub fn dead_marker_counts(&self) -> (usize, usize) {
        self.blocking.dead_marker_counts()
    }

    pub fn priority_up(&mut self, account: &Account) -> PriorityUpResult {
        self.priority_up_with(account, Self::PRIORITY_INCREASE)
    }

    pub fn priority_up_with(&mut self, account: &Account, increment: Priority) -> PriorityUpResult {
        if account.is_zero() {
            return PriorityUpResult::InvalidAccount;
        }

        if !self.blocked(account) {
            let updated = self.priorities.modify(account, |entry| {
                entry.priority = Self::higher_priority(entry.priority, increment);
                entry.fails = 0;
                true // keep this entry
            });

            match updated {
                ChangePriorityResult::Updated | ChangePriorityResult::Deleted => {
                    PriorityUpResult::Updated
                }
                ChangePriorityResult::NotFound => {
                    let pull_type = self.pull_type_decider.decide_pull_type();
                    self.priorities
                        .insert(PriorityEntry::new(*account, increment, pull_type));

                    self.trim_overflow();
                    PriorityUpResult::Inserted
                }
            }
        } else {
            PriorityUpResult::AccountBlocked
        }
    }

    fn higher_priority(priority: Priority, increment: Priority) -> Priority {
        min(priority + increment, Self::PRIORITY_MAX)
    }

    pub fn priority_down(&mut self, account: &Account) -> PriorityDownResult {
        if account.is_zero() {
            return PriorityDownResult::InvalidAccount;
        }

        let change_result = self.priorities.modify(account, |entry| {
            let new_priority = entry.priority / Self::PRIORITY_DIVIDE;
            if entry.fails >= CandidateAccounts::MAX_FAILS
                || entry.fails as f64 >= entry.priority.as_f64()
                || new_priority <= Self::PRIORITY_CUTOFF
            {
                false // delete entry
            } else {
                entry.fails += 1;
                entry.priority = new_priority;
                true // keep
            }
        });

        match change_result {
            ChangePriorityResult::Updated => PriorityDownResult::Deprioritized,
            ChangePriorityResult::Deleted => {
                self.gap_targets.remove(account);
                self.blocking.record_dep_erase(account);
                PriorityDownResult::Erased
            }
            ChangePriorityResult::NotFound => PriorityDownResult::AccountNotFound,
        }
    }

    fn dep_sync_priority(&self, account: &Account) -> Priority {
        match self.blocking.dep_erase_count(account) {
            0 => Self::PRIORITY_INITIAL,
            // Floor at 0.5 (> 2 * PRIORITY_CUTOFF) so a failed optimistic head pull
            // (`fails == 0`) survives `priority_down` to `fails == 1` and escalates to
            // targeted `dep_hash` / `PullType::Safe` healing before being erased.
            _ => Priority::new(0.5),
        }
    }

    pub fn priority_set_initial(&mut self, account: &Account) -> bool {
        self.priority_set(account, Self::PRIORITY_INITIAL)
    }

    /// Inserts an account with `PullType::Safe`, or promotes an already-prioritized account to
    /// `PullType::Safe` so that stale elections / dependency providers are polled first.
    pub fn priority_set_safe(&mut self, account: &Account) -> bool {
        if account.is_zero() || self.blocked(account) || self.blocking.is_dead_account(account) {
            return false;
        }
        let dep_prio = self.dep_sync_priority(account);
        if self.priorities.contains(account) {
            self.priorities.modify(account, |entry| {
                entry.pull_type = PullType::Safe;
                if entry.fails == 0 && entry.priority < dep_prio {
                    entry.priority = dep_prio;
                }
                true
            });
            false
        } else {
            let inserted = Self::priority_set_impl(
                account,
                dep_prio,
                PullType::Safe,
                &self.blocking,
                &mut self.priorities,
            );
            self.trim_overflow();
            inserted
        }
    }

    pub fn priority_set(&mut self, account: &Account, priority: Priority) -> bool {
        let pull_type = self.pull_type_decider.decide_pull_type();
        let inserted =
            Self::priority_set_impl(account, priority, pull_type, &self.blocking, &mut self.priorities);
        self.trim_overflow();
        inserted
    }

    fn priority_set_impl(
        account: &Account,
        priority: Priority,
        pull_type: super::pull_type_decider::PullType,
        blocking: &BlockingContainer,
        priorities: &mut PriorityContainer,
    ) -> bool {
        if account.is_zero() || blocking.is_dead_account(account) {
            return false;
        }

        if !blocking.contains(account) && !priorities.contains(account) {
            priorities.insert(PriorityEntry::new(*account, priority, pull_type));
            true
        } else {
            false
        }
    }

    pub fn priority_erase(&mut self, account: &Account) -> bool {
        if account.is_zero() {
            return false;
        }
        self.gap_targets.remove(account);
        self.priorities.remove(account).is_some()
    }

    pub fn block(&mut self, account: Account, dependency: BlockHash, now: Timestamp) -> bool {
        debug_assert!(!account.is_zero());
        self.gap_targets.remove(&account);
        let removed = self.priorities.remove(&account);
        if self.blocking.is_dead_dependency(&dependency) {
            self.blocking.remove(&account);
            self.record_block_failure(account, dependency, 1);
            return false;
        }
        #[cfg(not(test))]
        if self
            .blocking
            .get(&account)
            .map_or(false, |e| e.dependency != dependency)
        {
            self.blocking.remove(&account);
        }
        #[cfg(not(test))]
        let should_insert = removed.is_some() || !self.blocking.contains(&account);
        #[cfg(test)]
        let should_insert = removed.is_some();

        if should_insert {
            if !self.blocking.insert(BlockingEntry {
                account,
                dependency,
                dependency_account: Account::zero(),
                added: now,
            }) {
                self.record_block_failure(account, dependency, 2);
                return false;
            }
            #[cfg(not(test))]
            if let Some(entry) = self.blocking.get(&account) {
                let dep_acc = entry.dependency_account;
                if !dep_acc.is_zero() {
                    let (ancestor, cycle_acc) = self.blocking.resolve_ancestor_or_cycle(&dep_acc);
                    if let Some(cycle_acc) = cycle_acc {
                        // Never immediately re-unblock `account` (which just failed with GapSource)
                        // without advancing around the cycle; prefer `dep_acc` targeted directly at
                        // `dependency` so `BlocksByHash(dependency)` heals internal gaps/forks.
                        let break_acc = if cycle_acc == account && dep_acc != account {
                            dep_acc
                        } else {
                            cycle_acc
                        };
                        let target_dep = if break_acc == dep_acc {
                            Some(dependency)
                        } else {
                            None
                        };
                        self.unblock_cycle_member(break_acc, target_dep);
                        self.priority_set_safe(&break_acc);
                    } else if let Some(target) = ancestor {
                        self.priority_set_safe(&target);
                    }
                }
            }

            self.trim_overflow();
            true
        } else {
            self.record_block_failure(account, dependency, 3);
            false
        }
    }

    pub fn clear_account_failures(&mut self, account: &Account) {
        self.blocking.clear_account_failures(account);
    }

    pub fn record_unreceivable(&mut self, account: &Account) -> bool {
        self.blocking.record_unreceivable(account)
    }

    pub fn mark_dead_dependency_account(&mut self, account: &Account) -> usize {
        self.gap_targets.remove(account);
        self.blocking.mark_dead_dependency_account(account)
    }

    pub fn mark_dead_dependency(&mut self, hash: &BlockHash) -> usize {
        self.blocking.mark_dead_dependency(hash)
    }

    /// Unblocks a cycle member and targets it at the exact missing send hash waited on by its
    /// dependent(s), so `PriorityRequester` issues `BlocksByHash(dep)` instead of re-pulling
    /// `head` into the same `GapSource` loop.
    pub fn unblock_cycle_member(
        &mut self,
        account: Account,
        target_hash: Option<BlockHash>,
    ) -> bool {
        let dep = target_hash
            .filter(|h| !h.is_zero())
            .or_else(|| self.blocking.next_dependency_for_account(&account));
        if self.unblock(account, None) {
            if let Some(dep_hash) = dep {
                self.set_gap_target(account, dep_hash);
            }
            true
        } else {
            false
        }
    }

    pub fn unblock(&mut self, account: Account, hash: Option<BlockHash>) -> bool {
        if account.is_zero() {
            return false;
        }

        // Unblock only if the dependency is fulfilled
        if let Some(existing) = self.blocking.get(&account) {
            let hash_matches = if let Some(hash) = hash {
                hash == existing.dependency
            } else {
                true
            };

            if hash_matches {
                debug_assert!(!self.priorities.contains(&account));
                let pull_type = self.pull_type_decider.decide_pull_type();
                let prio = Self::PRIORITY_INITIAL;
                self.priorities
                    .insert(PriorityEntry::new(account, prio, pull_type));
                self.blocking.remove(&account);
                self.trim_overflow();
                return true;
            }
        }

        false
    }

    pub fn unblock_hash(&mut self, hash: &BlockHash) -> usize {
        let accounts = self.blocking.accounts_by_dependency(hash);
        let mut unblocked = 0;
        for account in accounts {
            if self.unblock(account, Some(*hash)) {
                unblocked += 1;
            }
        }
        unblocked
    }

    pub fn has_dependency(&self, hash: &BlockHash) -> bool {
        self.blocking.has_dependency(hash)
    }

    pub fn next_dependency_for_account(&mut self, dep_account: &Account) -> Option<BlockHash> {
        self.blocking.next_dependency_for_account(dep_account)
    }

    pub fn set_gap_target(&mut self, account: Account, target: BlockHash) -> bool {
        if account.is_zero() || target.is_zero() {
            self.gap_targets.remove(&account);
            return false;
        }
        let steps = self
            .gap_targets
            .get(&account)
            .map(|(_, s)| s.saturating_add(1))
            .unwrap_or(1);
        if steps > 32 {
            self.gap_targets.remove(&account);
            return false;
        }
        if self.gap_targets.len() >= 16384 && !self.gap_targets.contains_key(&account) {
            self.gap_targets.clear();
        }
        self.gap_targets.insert(account, (target, steps));
        true
    }

    pub fn set_forward_gap_target(&mut self, account: Account, target: BlockHash) -> bool {
        if account.is_zero() || target.is_zero() {
            self.gap_targets.remove(&account);
            return false;
        }
        if self.gap_targets.len() >= 16384 && !self.gap_targets.contains_key(&account) {
            self.gap_targets.clear();
        }
        self.gap_targets.insert(account, (target, 0));
        true
    }

    pub fn clear_gap_target(&mut self, account: &Account) {
        self.gap_targets.remove(account);
    }

    pub fn gap_target(&self, account: &Account) -> Option<BlockHash> {
        self.gap_targets.get(account).map(|(h, _)| *h)
    }

    /// Returns the currently blocked accounts and the block hashes they wait for.
    ///
    /// Callers can resolve the hashes without holding the BootstrapState lock, then
    /// call `unblock(account, Some(hash))` to apply the result.
    pub fn blocked_dependencies(&self) -> alloc::vec::Vec<(Account, BlockHash)> {
        self.blocking
            .iter_by_insertion_order()
            .map(|entry| (entry.account, entry.dependency))
            .collect()
    }

    pub fn sample_dependencies(&self, start: BlockHash, count: usize) -> (alloc::vec::Vec<BlockHash>, BlockHash) {
        self.blocking.sample_dependencies(start, count)
    }

    pub fn unblock_fulfilled(&mut self, ledger: &Ledger) -> usize {
        let any = ledger.any();
        let mut unblocked = 0;
        let entries: alloc::vec::Vec<(Account, BlockHash)> = self
            .blocking
            .iter_by_insertion_order()
            .filter(|e| any.block_exists_or_pruned(&e.dependency))
            .map(|e| (e.account, e.dependency))
            .collect();

        for (account, dependency) in entries {
            if self.unblock(account, Some(dependency)) {
                unblocked += 1;
            }
        }
        unblocked
    }

    /// Should be called periodically to remove old entries from the blocking set
    pub fn decay_blocking(&mut self, now: Timestamp) -> usize {
        let cutoff = now - self.config.blocking_decay;
        self.blocking
            .expire_dead_markers(now, self.config.blocking_decay);
        #[cfg(not(test))]
        {
            self.blocking.remove_older_than_bounded(cutoff, 512)
        }
        #[cfg(test)]
        {
            self.blocking.remove_older_than(cutoff)
        }
    }

    pub fn count_by_dependency_account(&self, account: &Account) -> usize {
        self.blocking.count_by_dependency_account(account)
    }

    /// Diagnostics only: top `n` dependency accounts by blocked-waiter count, including what
    /// each one is itself blocked on and the root its dependency chain resolves to.
    pub fn top_blockers(&self, n: usize) -> alloc::vec::Vec<BlockerInfo> {
        self.blocking
            .top_dependency_accounts(n)
            .into_iter()
            .map(|(acc, waiters)| {
                let own = self.blocking.get(&acc);
                let (root, cycle) = if own.is_some() {
                    self.blocking.resolve_ancestor_or_cycle(&acc)
                } else {
                    (None, None)
                };
                BlockerInfo {
                    account: acc,
                    waiters,
                    prioritized: self.priorities.contains(&acc),
                    blocked: own.is_some(),
                    dead: self.blocking.is_dead_account(&acc),
                    own_dependency: own.map(|e| e.dependency).unwrap_or_default(),
                    own_dependency_account: own.map(|e| e.dependency_account).unwrap_or_default(),
                    root,
                    cycle,
                }
            })
            .collect()
    }

    /// Diagnostics only: up to `n` prioritized accounts as
    /// `(account, priority, fails, is_safe_pull, gap_target)`.
    pub fn priority_snapshot(
        &self,
        n: usize,
    ) -> alloc::vec::Vec<(Account, f64, usize, bool, Option<BlockHash>)> {
        self.priorities
            .iter()
            .take(n)
            .filter_map(|(_, acc)| self.priorities.get(acc))
            .map(|e| {
                (
                    e.account,
                    e.priority.as_f64(),
                    e.fails,
                    e.pull_type == PullType::Safe,
                    self.gap_target(&e.account),
                )
            })
            .collect()
    }

    /// Diagnostics only: up to `n` blocked accounts whose dependency account is unknown.
    pub fn unknown_blockers(&self, n: usize) -> alloc::vec::Vec<(Account, BlockHash)> {
        self.blocking.unknown_dependencies(n)
    }

    pub fn blocking_unknown_len(&self) -> usize {
        self.blocking.count_by_dependency_account(&Account::zero())
    }

    pub fn resolve_ancestor_or_cycle(&self, start: &Account) -> (Option<Account>, Option<Account>) {
        self.blocking.resolve_ancestor_or_cycle(start)
    }

    pub fn resolve_unblocked_ancestor(&self, start: &Account) -> Option<Account> {
        self.blocking.resolve_unblocked_ancestor(start)
    }

    pub fn find_cycle_member(&self, start: &Account) -> Option<Account> {
        self.blocking.find_cycle_member(start)
    }

    #[allow(dead_code)]
    pub fn last_request(&self, account: &Account) -> Option<Timestamp> {
        self.priorities
            .get(account)
            .map(|i| i.last_request)
            .flatten()
    }

    pub fn set_last_request(&mut self, account: &Account, now: Timestamp) {
        debug_assert!(!account.is_zero());
        self.priorities.set_last_request(account, Some(now));
    }

    pub fn reset_last_request(&mut self, account: &Account) {
        debug_assert!(!account.is_zero());

        self.priorities.set_last_request(account, None);
    }

    /// Sets information about the account chain that contains the block hash
    pub fn dependency_update(
        &mut self,
        dependency: &BlockHash,
        dependency_account: Account,
    ) -> usize {
        debug_assert!(!dependency_account.is_zero());
        let updated = self
            .blocking
            .modify_dependency_account(dependency, dependency_account);
        updated
    }

    /// Erase the oldest entries
    fn trim_overflow(&mut self) {
        while !self.priorities.is_empty() && self.priorities.len() > self.config.priorities_max {
            self.priorities.pop_lowest_prio();
        }
        while self.blocking.len() > self.config.blocking_max {
            self.blocking.pop_oldest();
        }
    }

    /// Sampling
    pub fn next_priority(
        &self,
        now: Timestamp,
        filter: impl Fn(&Account) -> bool,
    ) -> PriorityResult {
        if self.priorities.is_empty() {
            return Default::default();
        }

        let cutoff = now - self.config.cooldown;
        let Some(entry) = self.priorities.next_priority(cutoff, filter) else {
            return Default::default();
        };

        PriorityResult {
            account: entry.account,
            priority: entry.priority,
            fails: entry.fails,
            pull_type: entry.pull_type,
            target_hash: BlockHash::zero(),
        }
    }

    pub fn next_blocking(&self, now: Timestamp, filter: impl Fn(&BlockHash) -> bool) -> BlockHash {
        if self.blocking.len() == 0 {
            return BlockHash::zero();
        }

        self.blocking.next(now, filter).unwrap_or_default()
    }

    pub fn dependency_failed(&mut self, hash: &BlockHash, now: Timestamp) {
        let _fails = self.blocking.dependency_failed(hash, now);
        #[cfg(not(test))]
        if _fails >= 8 {
            self.unblock_hash(hash);
        }
    }

    /// Sets information about the account chain that contains the block hash
    /// Returns the number of inserted accounts
    pub fn sync_dependencies(&mut self) -> usize {
        let mut inserted = 0;
        let mut scanned = 0usize;
        #[cfg(not(test))]
        let mut resolved_walks = 0usize;
        #[cfg(not(test))]
        let mut cycle_accounts = alloc::vec::Vec::new();
        let start = if self.sync_dep_cursor.is_zero() {
            Account::from(1)
        } else {
            self.sync_dep_cursor
        };
        let mut next_cursor = Account::from(1);

        // Sample bounded batch of unique known dependency accounts (> account 0)
        let dep_accounts: alloc::vec::Vec<Account> = self
            .blocking
            .iter_dep_accounts(start)
            .take(4096)
            .copied()
            .collect();
        for dep_account in &dep_accounts {
            if self.priorities.len() >= self.config.priorities_max {
                next_cursor = *dep_account;
                break;
            }
            scanned += 1;
            #[cfg(not(test))]
            let (pull_type, dep_prio) = (PullType::Safe, self.dep_sync_priority(dep_account));
            #[cfg(test)]
            let (pull_type, dep_prio) = (
                self.pull_type_decider.decide_pull_type(),
                Self::PRIORITY_INITIAL,
            );
            if Self::priority_set_impl(
                dep_account,
                dep_prio,
                pull_type,
                &self.blocking,
                &mut self.priorities,
            ) {
                inserted += 1;
            } else {
                #[cfg(not(test))]
                if resolved_walks < 64 && self.blocking.contains(dep_account) {
                    resolved_walks += 1;
                    let (resolved, cycle_acc) =
                        self.blocking.resolve_ancestor_or_cycle(dep_account);
                    if let Some(cycle_acc) = cycle_acc {
                        cycle_accounts.push(cycle_acc);
                    } else if let Some(target_acc) = resolved {
                        let target_prio = self.dep_sync_priority(&target_acc);
                        if Self::priority_set_impl(
                            &target_acc,
                            target_prio,
                            pull_type,
                            &self.blocking,
                            &mut self.priorities,
                        ) {
                            inserted += 1;
                        }
                    }
                }
            }
            if scanned >= 4096 {
                next_cursor = dep_account.inc().unwrap_or_else(|| Account::from(1));
                break;
            }
        }
        #[cfg(not(test))]
        for cycle_acc in cycle_accounts {
            if self.unblock_cycle_member(cycle_acc, None) {
                inserted += 1;
            }
        }
        self.sync_dep_cursor = next_cursor;

        self.trim_overflow();
        inserted
    }

    pub fn blocked(&self, account: &Account) -> bool {
        self.blocking.contains(account)
    }

    pub fn prioritized(&self, account: &Account) -> bool {
        self.priorities.contains(account)
    }

    pub fn priority_len(&self) -> usize {
        self.priorities.len()
    }

    pub fn blocked_len(&self) -> usize {
        self.blocking.len()
    }

    pub fn unique_blocking_accounts(&self) -> usize {
        self.blocking.unique_blocking_accounts()
    }

    pub fn known_dependencies(&self) -> usize {
        self.blocking.known_dependencies()
    }

    pub fn blocking_reinsertable(&self) -> usize {
        self.blocking
            .reinsertable()
            .filter(|acc| !self.priorities.contains(acc))
            .count()
    }

    pub fn iter_priorities(&self) -> impl Iterator<Item = (Priority, &Account)> {
        self.priorities.iter()
    }

    pub fn iter_blocked(&self) -> impl Iterator<Item = &BlockingEntry> {
        self.blocking.iter_by_insertion_order()
    }

    pub fn priority_full(&self) -> bool {
        self.priorities.len() >= self.config.priorities_max
    }

    pub fn priority_half_full(&self) -> bool {
        self.priorities.len() > self.config.priorities_max / 2
    }

    pub fn blocked_half_full(&self) -> bool {
        self.blocking.len() > self.config.blocking_max / 2
    }

    /// Accounts in the ledger but not in priority list are assumed priority 1.0f
    /// Blocked accounts are assumed priority 0.0f
    #[allow(dead_code)]
    pub fn priority(&self, account: &Account) -> Priority {
        if !self.blocked(account) {
            if let Some(existing) = self.priorities.get(account) {
                return existing.priority;
            }
        }
        return Priority::ZERO;
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.priorities.clear();
        self.blocking.clear();
        self.gap_targets.clear();
    }

    pub fn container_info(&self) -> ContainerInfo {
        // Count blocking entries with their dependency account unknown
        let blocking_unknown = self.blocking.count_by_dependency_account(&Account::zero());
        [
            (
                "priorities",
                self.priorities.len(),
                PriorityContainer::ELEMENT_SIZE,
            ),
            (
                "blocking",
                self.blocking.len(),
                BlockingContainer::ELEMENT_SIZE,
            ),
            ("blocking_unknown", blocking_unknown, 0),
        ]
        .into()
    }
}

impl Default for CandidateAccounts {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

use super::pull_type_decider::PullType;

/// Diagnostics snapshot of one bootstrap dependency account (see `top_blockers`).
#[derive(Debug, Clone, PartialEq)]
pub struct BlockerInfo {
    pub account: Account,
    pub waiters: usize,
    pub prioritized: bool,
    pub blocked: bool,
    pub dead: bool,
    /// Block hash this account is itself waiting for (zero if not blocked).
    pub own_dependency: BlockHash,
    /// Account owning `own_dependency` (zero if unknown or not blocked).
    pub own_dependency_account: Account,
    /// First unblocked account on the dependency chain, if any.
    pub root: Option<Account>,
    /// Account where a dependency cycle was detected, if any.
    pub cycle: Option<Account>,
}

#[derive(Default, Debug, PartialEq)]
pub struct PriorityResult {
    pub account: Account,
    pub priority: Priority,
    pub fails: usize,
    pub pull_type: PullType,
    pub target_hash: BlockHash,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::state::PullTypeDecider;

    #[test]
    fn empty_blocked() {
        let candidates = CandidateAccounts::default();
        assert_eq!(candidates.blocked(&Account::from(1)), false);
    }

    #[test]
    fn block() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let hash = BlockHash::from(2);
        candidates.priority_up(&account);

        candidates.block(account, hash, Timestamp::new_test_instance());

        assert!(candidates.blocked(&account));
        assert_eq!(candidates.priority(&account), Priority::ZERO);
    }

    #[test]
    fn blocking_unknown_account_does_nothing() {
        let mut candidates = CandidateAccounts::default();
        let blocked = candidates.block(
            Account::from(1),
            BlockHash::from(2),
            Timestamp::new_test_instance(),
        );
        assert!(!blocked);
        assert_eq!(candidates.blocked_len(), 0);
    }

    #[test]
    fn unblock() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let hash = BlockHash::from(2);
        candidates.priority_up(&account);

        candidates.block(account, hash, Timestamp::new_test_instance());

        assert!(candidates.unblock(account, None));
        assert_eq!(candidates.blocked(&account), false);
    }

    #[test]
    fn unblock_zero_account() {
        let mut candidates = CandidateAccounts::default();
        assert!(!candidates.unblock(Account::zero(), None));
    }

    #[test]
    fn unblock_unknown_account() {
        let mut candidates = CandidateAccounts::default();
        assert!(!candidates.unblock(Account::from(1), None));
    }

    #[test]
    fn unblock_with_unfulfilled_dependency_does_nothing() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let hash = BlockHash::from(2);
        candidates.priority_set_initial(&account);
        candidates.block(account, hash, Timestamp::new_test_instance());

        let unblocked = candidates.unblock(account, Some(BlockHash::from(3)));
        assert!(!unblocked);
        assert!(candidates.blocked(&account));
    }

    #[test]
    fn unblock_with_unknown_dependency_does_nothing() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let dependency = BlockHash::from(2);
        let unknown_dependency = BlockHash::from(3);
        candidates.priority_set_initial(&account);
        candidates.block(account, dependency, Timestamp::new_test_instance());

        let unblocked = candidates.unblock(account, Some(unknown_dependency));
        assert!(!unblocked);
        assert!(candidates.blocked(&account));
    }

    #[test]
    fn priority_base() {
        let candidates = CandidateAccounts::default();
        assert_eq!(candidates.priority(&Account::from(1)), Priority::ZERO);
    }

    #[test]
    fn priority_unblock() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let hash = BlockHash::from(2);

        assert_eq!(candidates.priority_up(&account), PriorityUpResult::Inserted);
        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_INITIAL
        );

        candidates.block(account, hash, Timestamp::new_test_instance());
        candidates.unblock(account, None);

        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_INITIAL
        );
    }

    #[test]
    fn priority_up_down() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);

        candidates.priority_up(&account);
        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_INITIAL
        );

        candidates.priority_down(&account);
        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_INITIAL / CandidateAccounts::PRIORITY_DIVIDE
        );
    }

    #[test]
    fn priority_down_empty() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);

        candidates.priority_down(&account);

        assert_eq!(candidates.priority(&account), Priority::ZERO);
    }

    // Ensure priority value is bounded
    #[test]
    fn saturate_priority() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);

        for _ in 0..100 {
            candidates.priority_up(&account);
        }
        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_MAX
        );
    }

    #[test]
    fn priority_down_saturate() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        candidates.priority_up(&account);
        assert_eq!(
            candidates.priority(&account),
            CandidateAccounts::PRIORITY_INITIAL
        );
        for _ in 0..10 {
            candidates.priority_down(&account);
        }
        assert_eq!(candidates.prioritized(&account), false);
    }

    #[test]
    fn priority_set() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let prio = Priority::new(10.0);
        candidates.priority_set(&account, prio);
        assert_eq!(candidates.priority(&account), prio);
    }

    #[test]
    fn priority_up_for_zero_account_fails() {
        let mut candidates = CandidateAccounts::default();
        let result = candidates.priority_up(&Account::zero());
        assert_eq!(result, PriorityUpResult::InvalidAccount);
        assert_eq!(candidates.blocked_len(), 0);
        assert_eq!(candidates.priority_len(), 0);
    }

    #[test]
    fn priority_up_for_blocked_account_fails() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        candidates.priority_set_initial(&account);
        candidates.block(account, BlockHash::from(2), Timestamp::new_test_instance());
        let result = candidates.priority_up(&account);
        assert_eq!(result, PriorityUpResult::AccountBlocked);
        assert_eq!(candidates.blocked_len(), 1);
    }

    #[test]
    fn priority_down_for_zero_account_fails() {
        let mut candidates = CandidateAccounts::default();
        let result = candidates.priority_down(&Account::zero());
        assert_eq!(result, PriorityDownResult::InvalidAccount);
        assert_eq!(candidates.blocked_len(), 0);
        assert_eq!(candidates.priority_len(), 0);
    }

    #[test]
    fn priority_set_for_zero_account_fails() {
        let mut candidates = CandidateAccounts::default();
        let success = candidates.priority_set_initial(&Account::zero());
        assert_eq!(success, false);
        assert_eq!(candidates.blocked_len(), 0);
        assert_eq!(candidates.priority_len(), 0);
    }

    #[test]
    fn priority_set_fails_for_blocked_account() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        candidates.priority_set_initial(&account);
        candidates.block(account, BlockHash::from(2), Timestamp::new_test_instance());
        let success = candidates.priority_set(&account, Priority::new(42.0));

        assert_eq!(success, false);
        assert_eq!(candidates.blocked_len(), 1);
        assert_eq!(candidates.priority_len(), 0);
    }

    #[test]
    fn priority_erase() {
        let mut candidates = CandidateAccounts::default();
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        candidates.priority_set_initial(&account1);
        candidates.priority_set_initial(&account2);
        let removed = candidates.priority_erase(&account1);
        assert!(removed);
        assert!(!candidates.prioritized(&account1));
        assert!(candidates.prioritized(&account2));
    }

    #[test]
    fn priority_erase_zero_account() {
        let mut candidates = CandidateAccounts::default();
        assert!(!candidates.priority_erase(&Account::zero()));
    }

    #[test]
    fn set_last_request_for_unknown_account_does_nothing() {
        let mut candidates = CandidateAccounts::default();
        candidates.set_last_request(&Account::from(1), Timestamp::new_test_instance());
        assert_eq!(candidates.priority_len(), 0);
    }

    #[test]
    fn set_last_request() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        candidates.priority_set_initial(&account);
        let new_timestamp = Timestamp::new_test_instance() + Duration::from_secs(1000);
        candidates.set_last_request(&account, new_timestamp);
        assert_eq!(candidates.last_request(&account), Some(new_timestamp))
    }

    #[test]
    fn timestamp_reset() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        candidates.priority_set_initial(&account);
        candidates.reset_last_request(&account);
        assert_eq!(
            candidates.priorities.get(&account).unwrap().last_request,
            None
        );
    }

    #[test]
    fn trim_priorities_on_overflow() {
        let mut candidates = CandidateAccounts::new(CandidateAccountsConfig {
            priorities_max: 2,
            ..Default::default()
        });
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        let account3 = Account::from(3);
        candidates.priority_set(&account1, Priority::new(2.0));
        candidates.priority_set(&account2, Priority::new(1.0));
        candidates.priority_set(&account3, Priority::new(3.0));

        assert_eq!(candidates.priority_len(), 2);
        assert!(candidates.prioritized(&account1));
        assert!(candidates.prioritized(&account3));
        assert!(!candidates.prioritized(&account2));
    }

    #[test]
    fn trim_bocked_on_overflow() {
        let mut candidates = CandidateAccounts::new(CandidateAccountsConfig {
            blocking_max: 2,
            ..Default::default()
        });
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        let account3 = Account::from(3);
        candidates.priority_up(&account1);
        candidates.priority_up(&account2);
        candidates.priority_up(&account3);
        candidates.block(account1, BlockHash::from(1), Timestamp::new_test_instance());
        candidates.block(account2, BlockHash::from(2), Timestamp::new_test_instance());
        candidates.block(account3, BlockHash::from(3), Timestamp::new_test_instance());

        assert_eq!(candidates.blocked_len(), 2);
        assert!(candidates.blocked(&account2));
        assert!(candidates.blocked(&account3));
        assert!(!candidates.blocked(&account1));
    }

    #[test]
    fn next_priority_empty() {
        let candidates = CandidateAccounts::default();
        let next = candidates.next_priority(Timestamp::new_test_instance(), |_| true);
        assert_eq!(next, PriorityResult::default());
    }

    #[test]
    fn next_priority() {
        let mut candidates = CandidateAccounts::default();
        candidates.set_pull_type_decider(PullTypeDecider::new_null_with(
            PullType::Optimistic,
        ));
        let account = Account::from(1);
        candidates.priority_set_initial(&account);
        let now = Timestamp::new_test_instance();
        let next = candidates.next_priority(now, |_| true);
        assert_eq!(
            next,
            PriorityResult {
                account,
                priority: CandidateAccounts::PRIORITY_INITIAL,
                fails: 0,
                pull_type: PullType::Optimistic,
                target_hash: BlockHash::zero(),
            }
        )
    }

    #[test]
    fn next_priority_none_above_cutoff() {
        let mut candidates = CandidateAccounts::default();
        let now = Timestamp::new_test_instance();
        let account = Account::from(1);
        candidates.priority_up(&account);
        candidates.set_last_request(&account, now);
        let next = candidates.next_priority(now, |_| true);
        assert_eq!(next, PriorityResult::default());
    }

    #[test]
    fn next_priority_cutoff() {
        let config = CandidateAccountsConfig::default();
        let mut candidates = CandidateAccounts::new(config.clone());
        candidates.set_pull_type_decider(PullTypeDecider::new_null_with(
            PullType::Optimistic,
        ));
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        candidates.priority_set(&account1, Priority::new(100.0));
        candidates.priority_set(&account2, Priority::new(1.0));
        let now = Timestamp::new_test_instance();
        candidates.set_last_request(&account1, now - config.cooldown + Duration::from_millis(1));
        candidates.set_last_request(&account2, now - config.cooldown);
        let next = candidates.next_priority(now, |_| true);
        assert_eq!(
            next,
            PriorityResult {
                account: account2,
                priority: Priority::new(1.0),
                fails: 0,
                pull_type: PullType::Optimistic,
                target_hash: BlockHash::zero(),
            }
        );
    }

    #[test]
    fn next_priority_filter() {
        let config = CandidateAccountsConfig::default();
        let mut candidates = CandidateAccounts::new(config.clone());
        candidates.set_pull_type_decider(PullTypeDecider::new_null_with(
            PullType::Optimistic,
        ));
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        let account3 = Account::from(2);
        candidates.priority_set_initial(&account1);
        candidates.priority_set_initial(&account2);
        candidates.priority_set_initial(&account3);
        let now = Timestamp::new_test_instance();
        let next = candidates.next_priority(now, |a| *a == account2);
        assert_eq!(
            next,
            PriorityResult {
                account: account2,
                priority: CandidateAccounts::PRIORITY_INITIAL,
                fails: 0,
                pull_type: PullType::Optimistic,
                target_hash: BlockHash::zero(),
            }
        );
    }

    #[test]
    fn next_blocking_empty() {
        let candidates = CandidateAccounts::default();
        assert_eq!(
            candidates.next_blocking(Timestamp::new_test_instance(), |_| true),
            BlockHash::zero()
        );
    }

    #[test]
    fn next_blocking() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let dependency = BlockHash::from(2);
        candidates.priority_set_initial(&account);
        candidates.block(account, dependency, Timestamp::new_test_instance());
        assert_eq!(
            candidates.next_blocking(Timestamp::new_test_instance(), |_| true),
            dependency
        );
    }

    #[test]
    fn next_blocking_filter() {
        let mut candidates = CandidateAccounts::default();
        let account1 = Account::from(1);
        let account2 = Account::from(2);
        let account3 = Account::from(3);
        let dependency = BlockHash::from(2);
        candidates.priority_set_initial(&account1);
        candidates.priority_set_initial(&account2);
        candidates.priority_set_initial(&account3);
        candidates.block(
            account1,
            BlockHash::from(1000),
            Timestamp::new_test_instance(),
        );
        candidates.block(account2, dependency, Timestamp::new_test_instance());
        candidates.block(
            account3,
            BlockHash::from(2000),
            Timestamp::new_test_instance(),
        );
        assert_eq!(
            candidates.next_blocking(Timestamp::new_test_instance(), |h| *h == dependency),
            dependency
        );
    }

    #[test]
    fn sync_dependencies_empty() {
        let mut candidates = CandidateAccounts::default();
        let inserted = candidates.sync_dependencies();
        assert_eq!(inserted, 0);
    }

    #[test]
    fn sync_dependencies_insert_one_account() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let dependency_account = Account::from(2);
        let dependency = BlockHash::from(100);
        candidates.priority_set_initial(&account);
        candidates.block(account, dependency, Timestamp::new_test_instance());
        candidates.dependency_update(&dependency, dependency_account);

        let inserted = candidates.sync_dependencies();

        assert_eq!(inserted, 1);
        assert!(candidates.prioritized(&dependency_account));
    }

    #[test]
    fn sync_dependencies_doesnt_insert_when_dependency_account_already_prioritized() {
        let mut candidates = CandidateAccounts::default();
        let account = Account::from(1);
        let dependency_account = Account::from(2);
        let dependency = BlockHash::from(100);
        candidates.priority_set_initial(&account);
        candidates.block(account, dependency, Timestamp::new_test_instance());
        candidates.dependency_update(&dependency, dependency_account);
        candidates.priority_set_initial(&dependency_account);

        let inserted = candidates.sync_dependencies();

        assert_eq!(inserted, 0);
    }

    #[test]
    fn sync_dependencies_doesnt_insert_when_max_accounts_prioritized() {
        let config = CandidateAccountsConfig {
            priorities_max: 2,
            ..Default::default()
        };
        let mut candidates = CandidateAccounts::new(config);
        let account = Account::from(1);
        let dependency_account = Account::from(2);
        let dependency = BlockHash::from(100);
        candidates.priority_set_initial(&account);
        candidates.block(account, dependency, Timestamp::new_test_instance());
        candidates.dependency_update(&dependency, dependency_account);
        candidates.priority_set_initial(&Account::from(9999));
        candidates.priority_set_initial(&Account::from(8888));

        let inserted = candidates.sync_dependencies();

        assert_eq!(inserted, 0);
    }

    #[test]
    fn blocked_half_full() {
        let config = CandidateAccountsConfig {
            blocking_max: 3,
            ..Default::default()
        };
        let mut candidates = CandidateAccounts::new(config);
        let account1 = Account::from(1);
        let account2 = Account::from(2);

        assert!(!candidates.blocked_half_full());

        candidates.priority_set_initial(&account1);
        candidates.block(account1, BlockHash::from(1), Timestamp::new_test_instance());
        assert!(!candidates.blocked_half_full());

        candidates.priority_set_initial(&account2);
        candidates.block(account2, BlockHash::from(2), Timestamp::new_test_instance());
        assert!(candidates.blocked_half_full());
    }

    #[test]
    fn container_info() {
        let mut candidates = CandidateAccounts::default();
        candidates.priority_set_initial(&Account::from(1));
        candidates.priority_set_initial(&Account::from(2));
        candidates.priority_set_initial(&Account::from(3));
        candidates.block(
            Account::from(2),
            BlockHash::from(3),
            Timestamp::new_test_instance(),
        );
        candidates.dependency_update(&BlockHash::from(3), Account::from(1000));
        candidates.block(
            Account::from(3),
            BlockHash::from(4),
            Timestamp::new_test_instance(),
        );
        let info = candidates.container_info();
        assert_eq!(
            info,
            [
                ("priorities", 1, PriorityContainer::ELEMENT_SIZE),
                ("blocking", 2, BlockingContainer::ELEMENT_SIZE),
                ("blocking_unknown", 1, 0)
            ]
            .into()
        )
    }

    #[test]
    fn unreceivable_dependency_account_is_evicted_and_not_resynced() {
        let mut candidates = CandidateAccounts::default();
        let waiter = Account::from(10);
        let dep_acc = Account::from(20);
        let dep_hash = BlockHash::from(200);
        let now = Timestamp::new_test_instance();

        candidates.priority_set_initial(&waiter);
        assert!(candidates.block(waiter, dep_hash, now));
        assert_eq!(candidates.dependency_update(&dep_hash, dep_acc), 1);
        assert_eq!(candidates.sync_dependencies(), 1);
        assert!(candidates.prioritized(&dep_acc));

        // 1st strike allows one retry
        assert!(!candidates.record_unreceivable(&dep_acc));
        assert_eq!(candidates.blocked_len(), 1);

        // 2nd strike marks dep_acc and dep_hash dead, removing waiter from blocking
        assert!(candidates.record_unreceivable(&dep_acc));
        assert!(candidates.priority_erase(&dep_acc));
        assert_eq!(candidates.blocked_len(), 0);
        assert!(!candidates.prioritized(&dep_acc));
        assert!(!candidates.prioritized(&waiter));

        // sync_dependencies and priority_set must not re-insert dead dep_acc
        assert_eq!(candidates.sync_dependencies(), 0);
        assert!(!candidates.priority_set_initial(&dep_acc));
        assert!(!candidates.priority_set_safe(&dep_acc));

        // The waiter is transitively dead too (it cannot progress past the dead receive), so it
        // is neither re-prioritized nor re-blocked until the markers expire.
        assert!(!candidates.priority_set_initial(&waiter));
        assert!(!candidates.block(waiter, dep_hash, now));
        assert!(!candidates.prioritized(&waiter));
        assert_eq!(candidates.blocked_len(), 0);
    }

    #[test]
    fn dead_dependency_eviction_is_transitive_and_expires() {
        let mut candidates = CandidateAccounts::default();
        let root = Account::from(30);
        let middle = Account::from(20);
        let leaf = Account::from(10);
        let now = Timestamp::new_test_instance() + Duration::from_secs(3600);

        // middle waits on a send in root; leaf waits on a send in middle.
        candidates.priority_set_initial(&middle);
        assert!(candidates.block(middle, BlockHash::from(200), now));
        candidates.dependency_update(&BlockHash::from(200), root);
        candidates.priority_set_initial(&leaf);
        assert!(candidates.block(leaf, BlockHash::from(300), now));
        candidates.dependency_update(&BlockHash::from(300), middle);
        assert_eq!(candidates.blocked_len(), 2);

        assert_eq!(candidates.mark_dead_dependency_account(&root), 2);
        assert_eq!(candidates.blocked_len(), 0);
        assert_eq!(candidates.sync_dependencies(), 0);
        assert!(!candidates.priority_set_initial(&middle));

        // Markers expire after one blocking-decay period.
        candidates.decay_blocking(now);
        candidates.decay_blocking(now + Duration::from_secs(60 * 11));
        assert!(candidates.priority_set_initial(&middle));
    }

    #[test]
    fn unblock_cycle_member_sets_gap_target_and_deep_chain_resolves_root() {
        let mut candidates = CandidateAccounts::default();
        let now = Timestamp::new_test_instance();

        // 2-account cycle: acc_a waits on dep_b (owned by acc_b), acc_b waits on dep_a (owned by acc_a)
        let acc_a = Account::from(10);
        let acc_b = Account::from(20);
        let dep_a = BlockHash::from(100);
        let dep_b = BlockHash::from(200);
        candidates.priority_set_initial(&acc_a);
        candidates.block(acc_a, dep_b, now);
        candidates.dependency_update(&dep_b, acc_b);
        candidates.priority_set_initial(&acc_b);
        candidates.block(acc_b, dep_a, now);
        candidates.dependency_update(&dep_a, acc_a);

        assert!(candidates.unblock_cycle_member(acc_b, Some(dep_b)));
        assert!(!candidates.blocked(&acc_b));
        assert!(candidates.prioritized(&acc_b));
        assert_eq!(candidates.gap_target(&acc_b), Some(dep_b));

        // Deep acyclic chain (> 256 hops) must resolve to the unblocked root without false cycle
        let root = Account::from(10_000);
        let mut prev = root;
        for i in 1..=300u64 {
            let cur = Account::from(10_000 + i);
            let h = BlockHash::from(20_000 + i);
            candidates.priority_set_initial(&cur);
            candidates.block(cur, h, now);
            candidates.dependency_update(&h, prev);
            prev = cur;
        }
        assert_eq!(candidates.resolve_ancestor_or_cycle(&prev), (Some(root), None));
    }

    #[test]
    fn top_blockers_sorted_by_waiters() {
        let mut candidates = CandidateAccounts::default();
        let now = Timestamp::new_test_instance();
        let dep_a = Account::from(100);
        let dep_b = Account::from(200);
        // 3 waiters on dep_a, 1 waiter on dep_b, 1 waiter with unknown dependency account
        for i in 0..5u64 {
            let waiter = Account::from(10 + i);
            let hash = BlockHash::from(1000 + i);
            candidates.priority_set_initial(&waiter);
            candidates.block(waiter, hash, now);
            if i < 3 {
                candidates.dependency_update(&hash, dep_a);
            } else if i == 3 {
                candidates.dependency_update(&hash, dep_b);
            }
        }
        let top = candidates.top_blockers(8);
        assert_eq!(top.len(), 2);
        assert_eq!((top[0].account, top[0].waiters), (dep_a, 3));
        assert_eq!((top[1].account, top[1].waiters), (dep_b, 1));
        assert!(!top[0].blocked);
        assert_eq!(top[0].root, None);
        assert_eq!(candidates.top_blockers(1).len(), 1);
        let unknown = candidates.unknown_blockers(8);
        assert_eq!(unknown, alloc::vec![(Account::from(14), BlockHash::from(1004))]);
    }

    #[test]
    fn dep_sync_priority_backs_off_after_erasure_and_resets_on_progress() {
        let mut candidates = CandidateAccounts::default();
        let waiter = Account::from(11);
        let dep_acc = Account::from(22);
        let dep_hash = BlockHash::from(220);
        let now = Timestamp::new_test_instance();

        candidates.priority_set_initial(&waiter);
        candidates.block(waiter, dep_hash, now);
        candidates.dependency_update(&dep_hash, dep_acc);

        assert!(candidates.priority_set_safe(&dep_acc));
        assert_eq!(candidates.priority(&dep_acc), CandidateAccounts::PRIORITY_INITIAL);

        // Exhaust priority until erased -> records 1st dep erase
        while candidates.priority_down(&dep_acc) != PriorityDownResult::Erased {}
        assert!(!candidates.prioritized(&dep_acc));

        // Next safe insertion backs off to 0.5 (below Outdated 1.0)
        assert!(candidates.priority_set_safe(&dep_acc));
        assert_eq!(candidates.priority(&dep_acc), Priority::new(0.5));

        // Exhaust again -> 2nd dep erase keeps floor at 0.5 so 1st fail survives to fails == 1
        while candidates.priority_down(&dep_acc) != PriorityDownResult::Erased {}
        assert!(candidates.priority_set_safe(&dep_acc));
        assert_eq!(candidates.priority(&dep_acc), Priority::new(0.5));
        assert_eq!(
            candidates.priority_down(&dep_acc),
            PriorityDownResult::Deprioritized
        );
        assert_eq!(
            candidates.priority_down(&dep_acc),
            PriorityDownResult::Erased
        );

        // Progress resets backoff to PRIORITY_INITIAL
        candidates.priority_erase(&dep_acc);
        candidates.clear_account_failures(&dep_acc);
        assert!(candidates.priority_set_safe(&dep_acc));
        assert_eq!(candidates.priority(&dep_acc), CandidateAccounts::PRIORITY_INITIAL);
    }
}
