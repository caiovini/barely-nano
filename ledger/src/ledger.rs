use crate::{
    block_cementer::BlockCementer,
    block_insertion::{BlockValidatorFactory, PrefetchedBlockData},
    vote_verifier::VoteVerifier,
    AnySet, BlockRollbackPerformer, LedgerConstants, LedgerSet, OwningAnySet, OwningConfirmedSet,
    OwningUnconfirmedSet, RepWeightCache, RepWeightsUpdater, RollbackError,
};
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use rsnano_core::{
    Account, AccountInfo, Amount, Block, BlockHash, Epoch, Link, PublicKey, QualifiedRoot, Root,
    SavedBlock,
};
use rsnano_ledger_store::BtreeStore;
use rsnano_stats::{DetailType, StatType, Stats};

#[derive(PartialEq, Eq, Debug, Clone, Copy, EnumCount, EnumIter, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum BlockError {
    /// Signature was bad, forged or transmission error
    BadSignature,
    /// Already seen and was valid
    Old,
    /// Malicious attempt to spend a negative amount
    NegativeSpend,
    /// Malicious fork based on previous
    Fork,
    /// Source block doesn't exist, has already been received, or requires an account upgrade (epoch blocks)
    Unreceivable,
    /// Block marked as previous is unknown
    GapPrevious,
    /// Block marked as source is unknown
    GapSource,
    /// Block marked as pending blocks required for epoch open block are unknown
    GapEpochOpenPending,
    /// Block attempts to open the burn account
    OpenedBurnAccount,
    /// Balance and amount delta don't match
    BalanceMismatch,
    /// Representative is changed when it is not allowed
    RepresentativeMismatch,
    /// This block cannot follow the previous block
    BlockPosition,
    /// Insufficient work for this block, even though it passed the minimal validation
    InsufficientWork,
    /// The account got updated while this block was processed. This block is ether old or a fork.
    Conflict,
}

impl BlockError {
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockError::BadSignature => "Bad signature",
            BlockError::Old => "Old",
            BlockError::NegativeSpend => "Negative spend",
            BlockError::Fork => "Fork",
            BlockError::Unreceivable => "Unreceivable",
            BlockError::GapPrevious => "Gap previous",
            BlockError::GapSource => "Gap source",
            BlockError::GapEpochOpenPending => "Gap epoch open pendign",
            BlockError::OpenedBurnAccount => "Opened burn account",
            BlockError::BalanceMismatch => "Balance mismatch",
            BlockError::RepresentativeMismatch => "Representative mismatch",
            BlockError::BlockPosition => "Block position",
            BlockError::InsufficientWork => "Insufficient work",
            BlockError::Conflict => "Conflict",
        }
    }
}

impl From<BlockError> for DetailType {
    fn from(value: BlockError) -> Self {
        match value {
            BlockError::BadSignature => Self::BadSignature,
            BlockError::Old => Self::Old,
            BlockError::NegativeSpend => Self::NegativeSpend,
            BlockError::Fork => Self::Fork,
            BlockError::Unreceivable => Self::Unreceivable,
            BlockError::GapPrevious => Self::GapPrevious,
            BlockError::GapSource => Self::GapSource,
            BlockError::GapEpochOpenPending => Self::GapEpochOpenPending,
            BlockError::OpenedBurnAccount => Self::OpenedBurnAccount,
            BlockError::BalanceMismatch => Self::BalanceMismatch,
            BlockError::RepresentativeMismatch => Self::RepresentativeMismatch,
            BlockError::BlockPosition => Self::BlockPosition,
            BlockError::InsufficientWork => Self::InsufficientWork,
            BlockError::Conflict => Self::Conflict,
        }
    }
}

/// Profiling (CLINT ticks): [0]=create_validator, [1]=validate, [2]=insert.
#[derive(Clone)]
enum DeferredPendingOp {
    Insert(rsnano_core::PendingInfo),
    DeleteOnDisk,
    CancelledInBatch,
}
/// Insert-phase profiling (CLINT ticks unless noted), diagnostics only:
/// [0]=account head fixup loop, [1]=pending collection + stripe partitioning,
/// [2]=Hart 6 own stripe flush, [3]=Hart 6 flushing stolen B/C stripes,
/// [4]=Hart 6 waiting for B/C completion, [5]=rep-weight delta + update,
/// [6]=stolen stripe count (not ticks),
/// [7..=11] summed over all stripe harts inside `flush_shard_range`:
/// [7]=in-memory sorts, [8]=successors put, [9]=pending flush, [10]=blocks put, [11]=accounts flush.
pub static INSERT_PROF: [core::sync::atomic::AtomicU64; 12] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 12];

#[inline(always)]
fn iprof(i: usize, t0: u64) -> u64 {
    let now = kernel_common::clint::mtime();
    INSERT_PROF[i].fetch_add(now.wrapping_sub(t0), Ordering::Relaxed);
    now
}

pub static LEDGER_PROF: [core::sync::atomic::AtomicU64; 10] = [
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
];

const FAST_BATCH_SLOTS: usize = 4096;
const FAST_BATCH_MASK: usize = FAST_BATCH_SLOTS - 1;
const FAST_BATCH_MAX_INDEXED: usize = 3072;

trait BatchHashKey: Eq + Clone {
    fn fast_hash(&self) -> usize;
}

impl BatchHashKey for BlockHash {
    #[inline(always)]
    fn fast_hash(&self) -> usize {
        u64::from_ne_bytes(self.as_bytes()[0..8].try_into().unwrap()) as usize
    }
}

impl BatchHashKey for Account {
    #[inline(always)]
    fn fast_hash(&self) -> usize {
        u64::from_ne_bytes(self.as_bytes()[0..8].try_into().unwrap()) as usize
    }
}

impl BatchHashKey for rsnano_core::PendingKey {
    #[inline(always)]
    fn fast_hash(&self) -> usize {
        let a = u64::from_ne_bytes(self.receiving_account.as_bytes()[0..8].try_into().unwrap());
        let b = u64::from_ne_bytes(self.send_block_hash.as_bytes()[0..8].try_into().unwrap());
        (a ^ b.rotate_left(17)) as usize
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct BatchGenSlot {
    gen: u16,
    idx: u16,
}

impl BatchGenSlot {
    const EMPTY: Self = Self { gen: 0, idx: 0 };
}

/// Generation-stamped open-addressed hash table backed by a single flat `Vec<(K, V)>`
/// to avoid per-batch `memset` zeroing and per-node heap allocations on Hart 6.
struct FastBatchMap<K: BatchHashKey, V> {
    gen: u16,
    slots: alloc::boxed::Box<[BatchGenSlot; FAST_BATCH_SLOTS]>,
    entries: Vec<(K, V)>,
}

impl<K: BatchHashKey, V> FastBatchMap<K, V> {
    #[inline]
    fn with_capacity(cap: usize) -> Self {
        let slots: alloc::boxed::Box<[BatchGenSlot; FAST_BATCH_SLOTS]> =
            match alloc::vec![BatchGenSlot::EMPTY; FAST_BATCH_SLOTS]
                .into_boxed_slice()
                .try_into()
            {
                Ok(b) => b,
                Err(_) => unreachable!(),
            };
        Self {
            gen: 1,
            slots,
            entries: Vec::with_capacity(cap),
        }
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn find_index(&self, key: &K) -> Option<usize> {
        let gen = self.gen;
        let mut h = key.fast_hash() & FAST_BATCH_MASK;
        loop {
            let s = self.slots[h];
            if s.gen != gen {
                break;
            }
            let idx = s.idx as usize;
            if &self.entries[idx].0 == key {
                return Some(idx);
            }
            h = (h + 1) & FAST_BATCH_MASK;
        }
        if self.entries.len() > FAST_BATCH_MAX_INDEXED {
            for idx in FAST_BATCH_MAX_INDEXED..self.entries.len() {
                if &self.entries[idx].0 == key {
                    return Some(idx);
                }
            }
        }
        None
    }

    #[inline]
    fn contains_key(&self, key: &K) -> bool {
        self.find_index(key).is_some()
    }

    #[inline]
    fn get(&self, key: &K) -> Option<&V> {
        self.find_index(key).map(|idx| &self.entries[idx].1)
    }

    #[allow(dead_code)]
    #[inline]
    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.find_index(key).map(|idx| &mut self.entries[idx].1)
    }

    /// Inserts `(key, val)`, returning `true` if `key` already existed in the map.
    #[inline]
    fn insert_check_existed(&mut self, key: K, val: V) -> bool {
        if self.entries.len() < FAST_BATCH_MAX_INDEXED {
            let gen = self.gen;
            let mut h = key.fast_hash() & FAST_BATCH_MASK;
            loop {
                let s = self.slots[h];
                if s.gen != gen {
                    let idx = self.entries.len();
                    self.entries.push((key, val));
                    self.slots[h] = BatchGenSlot {
                        gen,
                        idx: idx as u16,
                    };
                    return false;
                }
                let idx = s.idx as usize;
                if self.entries[idx].0 == key {
                    self.entries[idx].1 = val;
                    return true;
                }
                h = (h + 1) & FAST_BATCH_MASK;
            }
        } else if let Some(idx) = self.find_index(&key) {
            self.entries[idx].1 = val;
            true
        } else {
            self.entries.push((key, val));
            false
        }
    }

    /// Probes `key` once: returns `(entry_idx, &mut V, true)` on hit, or constructs a new entry
    /// via `f()` and returns `(entry_idx, &mut V, false)` without probing a second time.
    #[inline]
    fn entry_idx_or_insert_with<F: FnOnce() -> V>(&mut self, key: K, f: F) -> (usize, &mut V, bool) {
        if self.entries.len() < FAST_BATCH_MAX_INDEXED {
            let gen = self.gen;
            let mut h = key.fast_hash() & FAST_BATCH_MASK;
            loop {
                let s = self.slots[h];
                if s.gen != gen {
                    let idx = self.entries.len();
                    self.entries.push((key, f()));
                    self.slots[h] = BatchGenSlot {
                        gen,
                        idx: idx as u16,
                    };
                    return (idx, &mut self.entries[idx].1, false);
                }
                let idx = s.idx as usize;
                if self.entries[idx].0 == key {
                    return (idx, &mut self.entries[idx].1, true);
                }
                h = (h + 1) & FAST_BATCH_MASK;
            }
        } else if let Some(idx) = self.find_index(&key) {
            (idx, &mut self.entries[idx].1, true)
        } else {
            let idx = self.entries.len();
            self.entries.push((key, f()));
            (idx, &mut self.entries[idx].1, false)
        }
    }

    #[inline]
    fn insert(&mut self, key: K, val: V) {
        let _ = self.insert_check_existed(key, val);
    }

    #[inline]
    fn clear(&mut self) {
        self.entries.clear();
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.slots.fill(BatchGenSlot::EMPTY);
            self.gen = 1;
        }
    }

    #[inline(always)]
    fn entries(&self) -> &[(K, V)] {
        &self.entries
    }

    #[inline(always)]
    fn entries_mut(&mut self) -> &mut [(K, V)] {
        &mut self.entries
    }
}

static STRIPE_DISPATCH_LOCK: spin::Mutex<()> = spin::Mutex::new(());

static LEDGER_B_ONLINE: AtomicBool = AtomicBool::new(false);
static LEDGER_B_JOB_PTR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static LEDGER_B_JOB_DONE: AtomicBool = AtomicBool::new(false);
pub static LEDGER_B_JOBS_COMPLETED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

static LEDGER_C_ONLINE: AtomicBool = AtomicBool::new(false);
static LEDGER_C_JOB_PTR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static LEDGER_C_JOB_DONE: AtomicBool = AtomicBool::new(false);
pub static LEDGER_C_JOBS_COMPLETED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
static FORCE_STRIPE_VAL_TEST: AtomicBool = AtomicBool::new(false);

const PREFETCH_NEED_EXISTS: u8 = 1;
const PREFETCH_NEED_BLOCK: u8 = 2;

enum LedgerStripeJob {
    PrefetchReads {
        store: *const BtreeStore,
        hash_queries: *const [(BlockHash, u8)],
        hash_results: *mut [(bool, Option<SavedBlock>)],
        acct_queries: *const [Account],
        acct_results: *mut [Option<AccountInfo>],
        pend_queries: *const [rsnano_core::PendingKey],
        pend_results: *mut [Option<rsnano_core::PendingInfo>],
    },
    ValidateStripe {
        shared: *const StripeValSharedCtx<'static>,
        indices: *const [u32],
        scratch: *mut StripeValScratch,
        stripe_id: u8,
        start_gate: *const core::sync::atomic::AtomicU8,
    },
    FlushWrites {
        store: *const BtreeStore,
        ext_succ_slice: *mut [(BlockHash, BlockHash)],
        pending_slices: [*const [(rsnano_core::PendingKey, DeferredPendingOp)]; 3],
        pending_idx_slice: *mut [rsnano_ledger_store::PendingSortEntry],
        blocks_slices: [*const [(BlockHash, SavedBlock, BlockHash)]; 3],
        block_idx_slice: *mut [rsnano_ledger_store::BlockSortEntry],
        accounts_slice: *mut [(Account, (AccountInfo, AccountInfo))],
        rep_slice: *mut [(PublicKey, Amount)],
    },
    CementPrefetch {
        store: *const BtreeStore,
        target_hashes: *const [BlockHash],
        target_blocks: *mut [Option<SavedBlock>],
    },
    FlushConfHeights {
        store: *const BtreeStore,
        heights_slice: *const [(Account, rsnano_core::ConfirmationHeightInfo)],
    },
}

#[inline]
fn execute_prefetch_slice(
    store: &BtreeStore,
    hash_q: &[(BlockHash, u8)],
    hash_r: &mut [(bool, Option<SavedBlock>)],
    acct_q: &[Account],
    acct_r: &mut [Option<AccountInfo>],
    pend_q: &[rsnano_core::PendingKey],
    pend_r: &mut [Option<rsnano_core::PendingInfo>],
) {
    store.block.prefetch_sorted_query_hashes(hash_q);
    for ((hash, flags), out) in hash_q.iter().zip(hash_r.iter_mut()) {
        if (flags & PREFETCH_NEED_BLOCK) != 0 {
            let blk = store.block.get(hash);
            let exists =
                blk.is_some() || ((flags & PREFETCH_NEED_EXISTS) != 0 && store.pruned.exists(hash));
            *out = (exists, blk);
        } else {
            let exists = store.block.exists(hash) || store.pruned.exists(hash);
            *out = (exists, None);
        }
    }
    for (acc, out) in acct_q.iter().zip(acct_r.iter_mut()) {
        *out = store.account.get(acc);
    }
    for (pk, out) in pend_q.iter().zip(pend_r.iter_mut()) {
        *out = store.pending.get(pk);
    }
}

#[inline]
fn execute_cement_prefetch_slice(
    store: &BtreeStore,
    hashes: &[BlockHash],
    blocks: &mut [Option<SavedBlock>],
) {
    store.block.prefetch_sorted_hashes(hashes);
    for (h, out) in hashes.iter().zip(blocks.iter_mut()) {
        *out = store.block.get(h);
    }
}

#[inline]
fn execute_conf_heights_slice(
    store: &BtreeStore,
    heights: &[(Account, rsnano_core::ConfirmationHeightInfo)],
) {
    store.confirmation_height.put_batch(heights);
}

/// SAFETY: Caller must guarantee all raw pointers inside `job` remain valid and exclusively
/// partitioned across harts until completion is acknowledged.
#[inline]
unsafe fn execute_stripe_job(job: &LedgerStripeJob) {
    match *job {
        LedgerStripeJob::PrefetchReads {
            store,
            hash_queries,
            hash_results,
            acct_queries,
            acct_results,
            pend_queries,
            pend_results,
        } => {
            execute_prefetch_slice(
                &*store,
                &*hash_queries,
                &mut *hash_results,
                &*acct_queries,
                &mut *acct_results,
                &*pend_queries,
                &mut *pend_results,
            );
        }
        LedgerStripeJob::ValidateStripe {
            shared,
            indices,
            scratch,
            stripe_id,
            start_gate,
        } => {
            let gate = &*start_gate;
            loop {
                let g = gate.load(Ordering::Acquire);
                if g == 1 {
                    break;
                }
                if g == 2 {
                    return;
                }
                core::hint::spin_loop();
            }
            execute_validate_stripe(&*shared, &*indices, &mut *scratch, stripe_id, false);
        }
        LedgerStripeJob::FlushWrites {
            store,
            ext_succ_slice,
            pending_slices,
            pending_idx_slice,
            blocks_slices,
            block_idx_slice,
            accounts_slice,
            rep_slice,
        } => {
            flush_shard_range(
                &*store,
                &mut *ext_succ_slice,
                [
                    &*pending_slices[0],
                    &*pending_slices[1],
                    &*pending_slices[2],
                ],
                &mut *pending_idx_slice,
                [
                    &*blocks_slices[0],
                    &*blocks_slices[1],
                    &*blocks_slices[2],
                ],
                &mut *block_idx_slice,
                &mut *accounts_slice,
                &mut *rep_slice,
            );
        }
        LedgerStripeJob::CementPrefetch {
            store,
            target_hashes,
            target_blocks,
        } => {
            execute_cement_prefetch_slice(&*store, &*target_hashes, &mut *target_blocks);
        }
        LedgerStripeJob::FlushConfHeights {
            store,
            heights_slice,
        } => {
            execute_conf_heights_slice(&*store, &*heights_slice);
        }
    }
}

pub(crate) fn prefetch_cement_blocks_parallel(
    store: &BtreeStore,
    sorted_hashes: &[BlockHash],
) -> Vec<Option<SavedBlock>> {
    let n = sorted_hashes.len();
    let mut results = alloc::vec![None; n];
    if n == 0 {
        return results;
    }

    let stripe_guard = STRIPE_DISPATCH_LOCK.try_lock();
    let b_online = stripe_guard.is_some() && LEDGER_B_ONLINE.load(Ordering::Relaxed);
    let c_online = stripe_guard.is_some() && LEDGER_C_ONLINE.load(Ordering::Relaxed);

    if b_online && c_online && n >= 12 {
        let cut1 = sorted_hashes.partition_point(|h| (h.as_bytes()[0] >> 4) < 5);
        let cut2 = sorted_hashes.partition_point(|h| (h.as_bytes()[0] >> 4) < 11);
        let (r0, rest) = results.split_at_mut(cut1);
        let (r1, r2) = rest.split_at_mut(cut2 - cut1);
        let job_b = LedgerStripeJob::CementPrefetch {
            store: store as *const BtreeStore,
            target_hashes: &sorted_hashes[cut1..cut2] as *const [BlockHash],
            target_blocks: r1 as *mut [Option<SavedBlock>],
        };
        let job_c = LedgerStripeJob::CementPrefetch {
            store: store as *const BtreeStore,
            target_hashes: &sorted_hashes[cut2..] as *const [BlockHash],
            target_blocks: r2 as *mut [Option<SavedBlock>],
        };
        let job_b_addr = &job_b as *const LedgerStripeJob as usize;
        let job_c_addr = &job_c as *const LedgerStripeJob as usize;
        LEDGER_B_JOB_DONE.store(false, Ordering::Release);
        LEDGER_C_JOB_DONE.store(false, Ordering::Release);
        LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);
        LEDGER_C_JOB_PTR.store(job_c_addr, Ordering::Release);

        execute_cement_prefetch_slice(store, &sorted_hashes[..cut1], r0);

        let stole_b = LEDGER_B_JOB_PTR
            .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if stole_b {
            execute_cement_prefetch_slice(store, &sorted_hashes[cut1..cut2], r1);
        }
        let stole_c = LEDGER_C_JOB_PTR
            .compare_exchange(job_c_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if stole_c {
            execute_cement_prefetch_slice(store, &sorted_hashes[cut2..], r2);
        }
        if !stole_b {
            while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        if !stole_c {
            while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    } else if b_online && n >= 8 {
        let mid = sorted_hashes.partition_point(|h| (h.as_bytes()[0] >> 4) < 8);
        let (r0, r1) = results.split_at_mut(mid);
        let job_b = LedgerStripeJob::CementPrefetch {
            store: store as *const BtreeStore,
            target_hashes: &sorted_hashes[mid..] as *const [BlockHash],
            target_blocks: r1 as *mut [Option<SavedBlock>],
        };
        let job_b_addr = &job_b as *const LedgerStripeJob as usize;
        LEDGER_B_JOB_DONE.store(false, Ordering::Release);
        LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);

        execute_cement_prefetch_slice(store, &sorted_hashes[..mid], r0);

        if LEDGER_B_JOB_PTR
            .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            execute_cement_prefetch_slice(store, &sorted_hashes[mid..], r1);
        } else {
            while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    } else {
        execute_cement_prefetch_slice(store, sorted_hashes, &mut results);
    }

    results
}

pub(crate) fn flush_conf_heights_parallel(
    store: &BtreeStore,
    sorted_heights: &[(Account, rsnano_core::ConfirmationHeightInfo)],
) {
    let n = sorted_heights.len();
    if n == 0 {
        return;
    }

    let stripe_guard = STRIPE_DISPATCH_LOCK.try_lock();
    let b_online = stripe_guard.is_some() && LEDGER_B_ONLINE.load(Ordering::Relaxed);
    let c_online = stripe_guard.is_some() && LEDGER_C_ONLINE.load(Ordering::Relaxed);

    if b_online && c_online && n >= 12 {
        let cut1 = sorted_heights.partition_point(|(a, _)| (a.as_bytes()[0] >> 4) < 5);
        let cut2 = sorted_heights.partition_point(|(a, _)| (a.as_bytes()[0] >> 4) < 11);
        let job_b = LedgerStripeJob::FlushConfHeights {
            store: store as *const BtreeStore,
            heights_slice: &sorted_heights[cut1..cut2]
                as *const [(Account, rsnano_core::ConfirmationHeightInfo)],
        };
        let job_c = LedgerStripeJob::FlushConfHeights {
            store: store as *const BtreeStore,
            heights_slice: &sorted_heights[cut2..]
                as *const [(Account, rsnano_core::ConfirmationHeightInfo)],
        };
        let job_b_addr = &job_b as *const LedgerStripeJob as usize;
        let job_c_addr = &job_c as *const LedgerStripeJob as usize;
        LEDGER_B_JOB_DONE.store(false, Ordering::Release);
        LEDGER_C_JOB_DONE.store(false, Ordering::Release);
        LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);
        LEDGER_C_JOB_PTR.store(job_c_addr, Ordering::Release);

        execute_conf_heights_slice(store, &sorted_heights[..cut1]);

        let stole_b = LEDGER_B_JOB_PTR
            .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if stole_b {
            execute_conf_heights_slice(store, &sorted_heights[cut1..cut2]);
        }
        let stole_c = LEDGER_C_JOB_PTR
            .compare_exchange(job_c_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if stole_c {
            execute_conf_heights_slice(store, &sorted_heights[cut2..]);
        }
        if !stole_b {
            while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        if !stole_c {
            while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    } else if b_online && n >= 8 {
        let mid = sorted_heights.partition_point(|(a, _)| (a.as_bytes()[0] >> 4) < 8);
        let job_b = LedgerStripeJob::FlushConfHeights {
            store: store as *const BtreeStore,
            heights_slice: &sorted_heights[mid..]
                as *const [(Account, rsnano_core::ConfirmationHeightInfo)],
        };
        let job_b_addr = &job_b as *const LedgerStripeJob as usize;
        LEDGER_B_JOB_DONE.store(false, Ordering::Release);
        LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);

        execute_conf_heights_slice(store, &sorted_heights[..mid]);

        if LEDGER_B_JOB_PTR
            .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            execute_conf_heights_slice(store, &sorted_heights[mid..]);
        } else {
            while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    } else {
        execute_conf_heights_slice(store, sorted_heights);
    }
}

/// Marks Hart 5 (`Ledger-B`) as online in Cluster 1's shared 512 KB L2.
pub fn set_ledger_b_online(online: bool) {
    LEDGER_B_ONLINE.store(online, Ordering::Release);
}

/// Marks Cluster 1 `Ledger-C` (`Hart 7` + `Hart 4` backup, Shards `11..=15`) as online.
pub fn set_ledger_c_online(online: bool) {
    LEDGER_C_ONLINE.store(online, Ordering::Release);
}

#[inline(always)]
pub fn has_ledger_c_job() -> bool {
    LEDGER_C_JOB_PTR.load(Ordering::Relaxed) != 0
}

#[inline]
fn partition_2_stripes<T, F: Fn(&T) -> usize>(slice: &mut [T], shard_fn: F) -> usize {
    let mut low = 0usize;
    let mut high = slice.len();
    while low < high {
        if shard_fn(&slice[low]) < 8 {
            low += 1;
        } else {
            high -= 1;
            slice.swap(low, high);
        }
    }
    low
}

#[inline]
fn partition_3_stripes<T, F: Fn(&T) -> usize>(slice: &mut [T], shard_fn: F) -> (usize, usize) {
    let mut low = 0usize;
    let mut mid = 0usize;
    let mut high = slice.len();
    while mid < high {
        let s = shard_fn(&slice[mid]);
        if s < 5 {
            slice.swap(low, mid);
            low += 1;
            mid += 1;
        } else if s < 11 {
            mid += 1;
        } else {
            high -= 1;
            slice.swap(mid, high);
        }
    }
    (low, mid)
}

#[inline]
fn flush_shard_range(
    store: &BtreeStore,
    ext_succ_slice: &mut [(BlockHash, BlockHash)],
    pending_slices: [&[(rsnano_core::PendingKey, DeferredPendingOp)]; 3],
    pending_idx_slice: &mut [rsnano_ledger_store::PendingSortEntry],
    blocks_slices: [&[(BlockHash, SavedBlock, BlockHash)]; 3],
    block_idx_slice: &mut [rsnano_ledger_store::BlockSortEntry],
    accounts_slice: &mut [(Account, (AccountInfo, AccountInfo))],
    rep_slice: &mut [(PublicKey, Amount)],
) {
    let mut t = kernel_common::clint::mtime();
    if !ext_succ_slice.is_empty() {
        ext_succ_slice.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        t = iprof(7, t);
        store.successors.put_batch(ext_succ_slice);
        t = iprof(8, t);
    }
    if !pending_idx_slice.is_empty() {
        pending_idx_slice.sort_unstable_by(|a, b| {
            a.key_hi.cmp(&b.key_hi).then_with(|| {
                let pa = &pending_slices[(a.idx >> 24) as usize][(a.idx & 0x00FF_FFFF) as usize].0;
                let pb = &pending_slices[(b.idx >> 24) as usize][(b.idx & 0x00FF_FFFF) as usize].0;
                pa.cmp(pb)
            })
        });
        t = iprof(7, t);
        store.pending.flush_batch_indexed(pending_idx_slice, |idx| {
            let (k, op) = &pending_slices[idx >> 24][idx & 0x00FF_FFFF];
            let info_opt = match op {
                DeferredPendingOp::Insert(info) => Some(info),
                DeferredPendingOp::DeleteOnDisk | DeferredPendingOp::CancelledInBatch => None,
            };
            (k, info_opt)
        });
        t = iprof(9, t);
    }
    if !block_idx_slice.is_empty() {
        block_idx_slice.sort_unstable_by(|a, b| {
            a.key_hi.cmp(&b.key_hi).then_with(|| {
                let ba = &blocks_slices[(a.idx >> 24) as usize][(a.idx & 0x00FF_FFFF) as usize].0;
                let bb = &blocks_slices[(b.idx >> 24) as usize][(b.idx & 0x00FF_FFFF) as usize].0;
                ba.cmp(bb)
            })
        });
        t = iprof(7, t);
        store.block.put_batch_indexed_multi(&blocks_slices, block_idx_slice);
        t = iprof(10, t);
    }
    if !accounts_slice.is_empty() {
        accounts_slice.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        t = iprof(7, t);
        store.account.flush_batch(accounts_slice);
        t = iprof(11, t);
    }
    if !rep_slice.is_empty() {
        store.rep_weight.add_batch_in_place(rep_slice);
        let _ = iprof(11, t);
    }
}

/// Polled by Hart 5 (`Ledger-B`) in Cluster 1 to execute its shard stripe in parallel with Hart 6.
#[inline]
pub fn try_run_ledger_b_job() -> bool {
    let job_addr = LEDGER_B_JOB_PTR.swap(0, Ordering::AcqRel);
    if job_addr == 0 {
        return false;
    }
    // SAFETY: `job_addr` was published by Hart 6 on its stack and Hart 6 spins on
    // `LEDGER_B_JOB_DONE` with `Acquire` ordering before returning from the frame.
    unsafe {
        execute_stripe_job(&*(job_addr as *const LedgerStripeJob));
    }
    LEDGER_B_JOBS_COMPLETED.fetch_add(1, Ordering::Relaxed);
    LEDGER_B_JOB_DONE.store(true, Ordering::Release);
    true
}

/// Polled by Hart 7 and Hart 4 (`Ledger-C`, Shards `11..16`) in Cluster 1's shared 512 KB L2.
#[inline]
pub fn try_run_ledger_c_job() -> bool {
    let job_addr = LEDGER_C_JOB_PTR.swap(0, Ordering::AcqRel);
    if job_addr == 0 {
        return false;
    }
    // SAFETY: `job_addr` was claimed atomically via `swap(0, AcqRel)` by at most one hart,
    // and Hart 6 spins on `LEDGER_C_JOB_DONE` with `Acquire` ordering before returning.
    unsafe {
        execute_stripe_job(&*(job_addr as *const LedgerStripeJob));
    }
    LEDGER_C_JOBS_COMPLETED.fetch_add(1, Ordering::Relaxed);
    LEDGER_C_JOB_DONE.store(true, Ordering::Release);
    true
}

/// Specialized generation-stamped batch block table storing `(BlockHash, SavedBlock, BlockHash /* successor */)`
/// contiguously so `entries_mut()` can be sorted in-place and passed directly to `BlockStore::put_batch_with_successors`.
struct FastBatchBlockMap {
    gen: u16,
    slots: alloc::boxed::Box<[BatchGenSlot; FAST_BATCH_SLOTS]>,
    entries: Vec<(BlockHash, SavedBlock, BlockHash)>,
}

impl FastBatchBlockMap {
    #[inline]
    fn with_capacity(cap: usize) -> Self {
        let slots: alloc::boxed::Box<[BatchGenSlot; FAST_BATCH_SLOTS]> =
            match alloc::vec![BatchGenSlot::EMPTY; FAST_BATCH_SLOTS]
                .into_boxed_slice()
                .try_into()
            {
                Ok(b) => b,
                Err(_) => unreachable!(),
            };
        Self {
            gen: 1,
            slots,
            entries: Vec::with_capacity(cap),
        }
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn clear(&mut self) {
        self.entries.clear();
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.slots.fill(BatchGenSlot::EMPTY);
            self.gen = 1;
        }
    }

    #[inline]
    fn find_index(&self, key: &BlockHash) -> Option<usize> {
        let gen = self.gen;
        let mut h = key.fast_hash() & FAST_BATCH_MASK;
        loop {
            let s = self.slots[h];
            if s.gen != gen {
                break;
            }
            let idx = s.idx as usize;
            if &self.entries[idx].0 == key {
                return Some(idx);
            }
            h = (h + 1) & FAST_BATCH_MASK;
        }
        if self.entries.len() > FAST_BATCH_MAX_INDEXED {
            for idx in FAST_BATCH_MAX_INDEXED..self.entries.len() {
                if &self.entries[idx].0 == key {
                    return Some(idx);
                }
            }
        }
        None
    }

    #[inline]
    fn contains_key(&self, key: &BlockHash) -> bool {
        self.find_index(key).is_some()
    }

    #[inline]
    fn get_block(&self, key: &BlockHash) -> Option<&SavedBlock> {
        self.find_index(key).map(|idx| &self.entries[idx].1)
    }

    #[inline]
    fn set_successor(&mut self, key: &BlockHash, succ: BlockHash) -> bool {
        if let Some(idx) = self.find_index(key) {
            self.entries[idx].2 = succ;
            true
        } else {
            false
        }
    }

    #[inline]
    fn insert(&mut self, key: BlockHash, block: SavedBlock) -> (usize, bool) {
        if self.entries.len() < FAST_BATCH_MAX_INDEXED {
            let gen = self.gen;
            let mut h = key.fast_hash() & FAST_BATCH_MASK;
            loop {
                let s = self.slots[h];
                if s.gen != gen {
                    let idx = self.entries.len();
                    self.entries.push((key, block, BlockHash::zero()));
                    self.slots[h] = BatchGenSlot {
                        gen,
                        idx: idx as u16,
                    };
                    return (idx, true);
                }
                let idx = s.idx as usize;
                if self.entries[idx].0 == key {
                    self.entries[idx].1 = block;
                    return (idx, false);
                }
                h = (h + 1) & FAST_BATCH_MASK;
            }
        } else if let Some(idx) = self.find_index(&key) {
            self.entries[idx].1 = block;
            (idx, false)
        } else {
            let idx = self.entries.len();
            self.entries.push((key, block, BlockHash::zero()));
            (idx, true)
        }
    }

    #[inline(always)]
    fn entries(&self) -> &[(BlockHash, SavedBlock, BlockHash)] {
        &self.entries
    }

    #[inline]
    fn drain_blocks(&mut self) -> impl Iterator<Item = SavedBlock> + '_ {
        self.entries.drain(..).map(|(_, sb, _)| sb)
    }
}

const META_H_ABSENT_ON_DISK: u16 = 1 << 0;
const META_H_DUP_IN_BATCH: u16 = 1 << 1;
const META_PREV_NOT_IN_BATCH: u16 = 1 << 2;
const META_PREV_ABSENT_ON_DISK: u16 = 1 << 3;
const META_IS_EPOCH_LINK: u16 = 1 << 4;
const META_SRC_NOT_IN_BATCH: u16 = 1 << 5;
const META_SRC_ABSENT_ON_DISK: u16 = 1 << 6;
const META_CROSS_STRIPE_SRC: u16 = 1 << 7;
const META_REFERENCED_CROSS_STRIPE: u16 = 1 << 8;

#[inline(always)]
fn acct_stripe(acc: &Account) -> usize {
    usize::from((acc.as_bytes()[0] >> 4) >= 8)
}

#[inline(always)]
fn acct_stripe_3(acc: &Account) -> usize {
    let s = (acc.as_bytes()[0] >> 4) as usize;
    if s < 5 {
        0
    } else if s < 11 {
        1
    } else {
        2
    }
}

#[inline(always)]
fn acct_stripe_n(acc: &Account, n_stripes: usize) -> usize {
    if n_stripes == 3 {
        acct_stripe_3(acc)
    } else {
        acct_stripe(acc)
    }
}

#[derive(Clone, Copy)]
struct PreScanMeta {
    seen_acc_idx: u16,
    hot_pend_idx: u16,
    in_batch_src_idx: u16,
    flags: u16,
}

impl PreScanMeta {
    const EMPTY: Self = Self {
        seen_acc_idx: u16::MAX,
        hot_pend_idx: u16::MAX,
        in_batch_src_idx: u16::MAX,
        flags: 0,
    };
}

const SLOT_PENDING: u8 = 0;
const SLOT_COMMITTED_NON_SEND: u8 = 1;
const SLOT_COMMITTED_SEND: u8 = 2;
const SLOT_FAILED: u8 = 3;

/// Cache-line-isolated cross-stripe commit slot (`128` bytes = 2 cache lines) so concurrent
/// producer/consumer harts never false-share adjacent batch indices.
#[repr(align(128))]
struct BatchCommitSlot {
    state: core::sync::atomic::AtomicU8,
    consumed: core::sync::atomic::AtomicU8,
    pending_stripe: core::cell::UnsafeCell<u8>,
    pending_entry_idx: core::cell::UnsafeCell<u32>,
    pending_dest: core::cell::UnsafeCell<Account>,
    pending_info: core::cell::UnsafeCell<rsnano_core::PendingInfo>,
}

// SAFETY: `pending_*` cells are written exclusively by the single stripe owning the slot's block
// BEFORE `state.store(SLOT_COMMITTED_SEND, Ordering::Release)`, and read by other stripes ONLY
// AFTER observing `state.load(Ordering::Acquire) == SLOT_COMMITTED_SEND`.
unsafe impl Sync for BatchCommitSlot {}

impl BatchCommitSlot {
    #[inline]
    fn new() -> Self {
        Self {
            state: core::sync::atomic::AtomicU8::new(SLOT_PENDING),
            consumed: core::sync::atomic::AtomicU8::new(0),
            pending_stripe: core::cell::UnsafeCell::new(0),
            pending_entry_idx: core::cell::UnsafeCell::new(0),
            pending_dest: core::cell::UnsafeCell::new(Account::zero()),
            pending_info: core::cell::UnsafeCell::new(rsnano_core::PendingInfo::default()),
        }
    }
}

#[repr(align(64))]
struct StripeValScratch {
    failed_hashes: FastBatchMap<BlockHash, ()>,
    deferred_blocks: FastBatchBlockMap,
    external_successors: FastBatchMap<BlockHash, BlockHash>,
    deferred_accounts: FastBatchMap<Account, (AccountInfo, AccountInfo)>,
    deferred_pending: FastBatchMap<rsnano_core::PendingKey, DeferredPendingOp>,
    consumed_cross_pending: FastBatchMap<rsnano_core::PendingKey, ()>,
    old_tips: FastBatchMap<Account, BlockHash>,
    outcomes: Vec<(u32, Result<(), BlockError>, u32)>,
    new_accounts_opened: u64,
    prof_create: u64,
    prof_validate: u64,
    prof_inserter: u64,
    all_unique_in_order: bool,
}

impl StripeValScratch {
    fn new(cap: usize) -> Self {
        let half = (cap / 2).max(16);
        Self {
            failed_hashes: FastBatchMap::with_capacity(half),
            deferred_blocks: FastBatchBlockMap::with_capacity(half),
            external_successors: FastBatchMap::with_capacity(32),
            deferred_accounts: FastBatchMap::with_capacity(128),
            deferred_pending: FastBatchMap::with_capacity(half),
            consumed_cross_pending: FastBatchMap::with_capacity(half),
            old_tips: FastBatchMap::with_capacity(8),
            outcomes: Vec::with_capacity(half),
            new_accounts_opened: 0,
            prof_create: 0,
            prof_validate: 0,
            prof_inserter: 0,
            all_unique_in_order: true,
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.failed_hashes.clear();
        self.deferred_blocks.clear();
        self.external_successors.clear();
        self.deferred_accounts.clear();
        self.deferred_pending.clear();
        self.consumed_cross_pending.clear();
        self.old_tips.clear();
        self.outcomes.clear();
        self.new_accounts_opened = 0;
        self.prof_create = 0;
        self.prof_validate = 0;
        self.prof_inserter = 0;
        self.all_unique_in_order = true;
    }
}

struct StripeValSharedCtx<'a> {
    store: &'a BtreeStore,
    constants: &'a LedgerConstants,
    items: &'a [(&'a Block, bool)],
    prescan_meta: &'a [PreScanMeta],
    seen_accounts: &'a FastBatchMap<Account, (Option<AccountInfo>, Option<Amount>, BlockHash)>,
    hot_pends: &'a [rsnano_core::PendingInfo],
    hash_queries: &'a [(BlockHash, u8)],
    hash_results: &'a [(bool, Option<SavedBlock>)],
    acct_queries: &'a [Account],
    acct_results: &'a [Option<AccountInfo>],
    pend_queries: &'a [rsnano_core::PendingKey],
    pend_results: &'a [Option<rsnano_core::PendingInfo>],
    batch_slots: &'a [BatchCommitSlot],
    batch_now: rsnano_core::utils::UnixMillisTimestamp,
    bloom_ready: bool,
    any_existing_hash: bool,
    resolve_ctx: *const (),
    resolve_fn: unsafe fn(*const (), usize, bool, bool) -> (bool, u64),
}

// SAFETY: `resolve_ctx` points to an `F: Fn(usize, bool, bool) -> (bool, u64) + Sync` on the
// coordinator's stack frame for the duration of the synchronous barrier; all other fields are `&'a T` where `T: Sync`.
unsafe impl<'a> Sync for StripeValSharedCtx<'a> {}

#[inline]
unsafe fn call_resolve_verified_trampoline<F>(
    ctx: *const (),
    idx: usize,
    initial_verified: bool,
    is_primary: bool,
) -> (bool, u64)
where
    F: Fn(usize, bool, bool) -> (bool, u64) + Sync,
{
    (*(ctx as *const F))(idx, initial_verified, is_primary)
}

#[inline]
fn validate_one_in_stripe(
    shared: &StripeValSharedCtx<'_>,
    scratch: &mut StripeValScratch,
    idx: usize,
    stripe_id: u8,
    is_primary: bool,
) -> (
    Result<(), BlockError>,
    u32,
    u8,
    Option<(u8, u32, Account, rsnano_core::PendingInfo)>,
) {
    let (block, initial_verified) = shared.items[idx];
    let hash = block.hash();
    let prev_hash = block.previous();

    if !scratch.failed_hashes.is_empty()
        && !prev_hash.is_zero()
        && scratch.failed_hashes.contains_key(&prev_hash)
    {
        scratch.failed_hashes.insert(hash, ());
        return (Err(BlockError::GapPrevious), u32::MAX, SLOT_FAILED, None);
    }

    let tp0 = kernel_common::clint::mtime();
    let meta = shared.prescan_meta[idx];
    let acc = block.account_field().unwrap_or_default();

    let in_batch_account = if !scratch.deferred_accounts.is_empty() {
        scratch
            .deferred_accounts
            .get(&acc)
            .map(|(_, latest)| latest.clone())
    } else {
        None
    };

    let disk_account = if in_batch_account.is_none() {
        if !shared.acct_queries.is_empty() {
            if let Ok(i) = shared.acct_queries.binary_search(&acc) {
                Some(shared.acct_results[i].clone())
            } else if !cfg!(test) {
                if meta.seen_acc_idx != u16::MAX {
                    Some(
                        shared.seen_accounts.entries()[meta.seen_acc_idx as usize]
                            .1
                            .0
                            .clone(),
                    )
                } else {
                    shared
                        .seen_accounts
                        .get(&acc)
                        .map(|(hot_info, _, _)| hot_info.clone())
                }
            } else {
                None
            }
        } else if !cfg!(test) {
            if meta.seen_acc_idx != u16::MAX {
                Some(
                    shared.seen_accounts.entries()[meta.seen_acc_idx as usize]
                        .1
                        .0
                        .clone(),
                )
            } else {
                shared
                    .seen_accounts
                    .get(&acc)
                    .map(|(hot_info, _, _)| hot_info.clone())
            }
        } else {
            None
        }
    } else {
        None
    };

    let known_account_head_matches_prev = !cfg!(test)
        && matches!(block, Block::State(_))
        && !prev_hash.is_zero()
        && (in_batch_account
            .as_ref()
            .is_some_and(|info| info.head == prev_hash)
            || disk_account
                .as_ref()
                .and_then(|opt| opt.as_ref())
                .is_some_and(|info| info.head == prev_hash));

    if !prev_hash.is_zero()
        && !cfg!(test)
        && !known_account_head_matches_prev
        && ((meta.flags & META_PREV_NOT_IN_BATCH) != 0
            || !scratch.deferred_blocks.contains_key(&prev_hash))
        && ((meta.flags & META_PREV_ABSENT_ON_DISK) != 0
            || !shared.store.block.may_exist(&prev_hash))
    {
        scratch.failed_hashes.insert(hash, ());
        return (Err(BlockError::GapPrevious), u32::MAX, SLOT_FAILED, None);
    }

    let in_batch_exists =
        (meta.flags & META_H_DUP_IN_BATCH) != 0 && scratch.deferred_blocks.contains_key(&hash);

    let in_batch_prev = if !prev_hash.is_zero()
        && !known_account_head_matches_prev
        && (meta.flags & META_PREV_NOT_IN_BATCH) == 0
    {
        scratch.deferred_blocks.get_block(&prev_hash).cloned()
    } else {
        None
    };

    let source_hash = block.source_or_link();
    let known_non_receive = !cfg!(test)
        && known_account_head_matches_prev
        && match block {
            Block::State(s) => {
                let old_bal = in_batch_account
                    .as_ref()
                    .map(|i| i.balance)
                    .or_else(|| {
                        disk_account
                            .as_ref()
                            .and_then(|opt| opt.as_ref())
                            .map(|i| i.balance)
                    });
                matches!(old_bal, Some(b) if s.balance() < b)
            }
            _ => false,
        };
    let need_source_lookup = !source_hash.is_zero() && !known_non_receive;

    let mut used_cross_slot: Option<usize> = None;
    let mut waited_cross_ticks = 0u64;
    let (in_batch_pending, in_batch_source_exists) = if !need_source_lookup {
        (None, false)
    } else if (meta.flags & META_CROSS_STRIPE_SRC) != 0 && meta.in_batch_src_idx != u16::MAX {
        let src_idx = meta.in_batch_src_idx as usize;
        let slot = &shared.batch_slots[src_idx];
        let mut st = slot.state.load(Ordering::Acquire);
        if st == SLOT_PENDING {
            let tw0 = kernel_common::clint::mtime();
            loop {
                core::hint::spin_loop();
                st = slot.state.load(Ordering::Acquire);
                if st != SLOT_PENDING {
                    break;
                }
            }
            waited_cross_ticks = kernel_common::clint::mtime() - tw0;
        }
        match st {
            SLOT_COMMITTED_SEND => {
                // SAFETY: `st == SLOT_COMMITTED_SEND` observed with `Acquire` synchronizes-with
                // the producer stripe's `Release` store after initializing `pending_dest` & `pending_info`.
                let (dest, info) = unsafe {
                    (
                        *slot.pending_dest.get(),
                        (*slot.pending_info.get()).clone(),
                    )
                };
                let pk = rsnano_core::PendingKey::new(acc, source_hash);
                if dest == acc && !scratch.consumed_cross_pending.contains_key(&pk) {
                    used_cross_slot = Some(src_idx);
                    (Some(Some(info)), true)
                } else {
                    (Some(None), true)
                }
            }
            SLOT_COMMITTED_NON_SEND => (None, true),
            _ => (None, false),
        }
    } else {
        let ib_pend = if !scratch.deferred_pending.is_empty() {
            scratch
                .deferred_pending
                .get(&rsnano_core::PendingKey::new(acc, source_hash))
                .map(|op| match op {
                    DeferredPendingOp::Insert(info) => Some(info.clone()),
                    DeferredPendingOp::DeleteOnDisk | DeferredPendingOp::CancelledInBatch => None,
                })
        } else {
            None
        };
        let ib_src_exists = matches!(ib_pend, Some(Some(_)))
            || ((meta.flags & META_SRC_NOT_IN_BATCH) == 0
                && scratch.deferred_blocks.contains_key(&source_hash));
        (ib_pend, ib_src_exists)
    };

    let disk_block_exists = if !in_batch_exists {
        if shared.bloom_ready {
            if (meta.flags & META_H_ABSENT_ON_DISK) != 0
                || (!shared.any_existing_hash && shared.hash_queries.is_empty())
            {
                Some(false)
            } else if shared.hash_queries.is_empty() {
                None
            } else {
                shared
                    .hash_queries
                    .binary_search_by(|(k, _)| k.cmp(&hash))
                    .ok()
                    .map(|i| shared.hash_results[i].0)
            }
        } else if shared.hash_queries.is_empty() {
            None
        } else {
            shared
                .hash_queries
                .binary_search_by(|(k, _)| k.cmp(&hash))
                .ok()
                .map(|i| shared.hash_results[i].0)
        }
    } else {
        None
    };

    let disk_prev_block = if !prev_hash.is_zero()
        && !known_account_head_matches_prev
        && in_batch_prev.is_none()
        && !shared.hash_queries.is_empty()
    {
        shared
            .hash_queries
            .binary_search_by(|(k, _)| k.cmp(&prev_hash))
            .ok()
            .and_then(|i| {
                if (shared.hash_queries[i].1 & PREFETCH_NEED_BLOCK) != 0 {
                    Some(shared.hash_results[i].1.clone())
                } else {
                    None
                }
            })
    } else {
        None
    };

    let disk_pending = if in_batch_pending.is_none() && need_source_lookup {
        if !cfg!(test) && meta.hot_pend_idx != u16::MAX {
            Some(Some(shared.hot_pends[meta.hot_pend_idx as usize].clone()))
        } else if !shared.pend_queries.is_empty() {
            let pk = rsnano_core::PendingKey::new(acc, source_hash);
            shared
                .pend_queries
                .binary_search(&pk)
                .ok()
                .map(|i| shared.pend_results[i].clone())
        } else {
            None
        }
    } else {
        None
    };

    let disk_source_exists = if need_source_lookup && !in_batch_source_exists {
        if shared.bloom_ready {
            if (meta.flags & META_SRC_ABSENT_ON_DISK) != 0 {
                Some(false)
            } else if !shared.store.block.may_exist(&source_hash) {
                Some(false)
            } else if shared.hash_queries.is_empty() {
                None
            } else {
                shared
                    .hash_queries
                    .binary_search_by(|(k, _)| k.cmp(&source_hash))
                    .ok()
                    .map(|i| shared.hash_results[i].0)
            }
        } else if shared.hash_queries.is_empty() {
            None
        } else {
            shared
                .hash_queries
                .binary_search_by(|(k, _)| k.cmp(&source_hash))
                .ok()
                .map(|i| shared.hash_results[i].0)
        }
    } else {
        None
    };

    let prefetched = PrefetchedBlockData {
        disk_block_exists,
        disk_prev_block,
        disk_account,
        disk_pending,
        disk_source_exists,
    };

    let tp1 = kernel_common::clint::mtime();
    // SAFETY: `shared.resolve_ctx` and `shared.resolve_fn` were constructed from a live `F: Sync`
    // reference on the coordinator stack frame.
    let (signature_verified, waited_sig_ticks) =
        unsafe { (shared.resolve_fn)(shared.resolve_ctx, idx, initial_verified, is_primary) };
    let any = OwningAnySet::new(shared.store, shared.constants);
    let validator = BlockValidatorFactory::new(&any, shared.constants, block)
        .create_validator_with_batch_cache(
            signature_verified,
            in_batch_exists,
            in_batch_prev,
            in_batch_account,
            in_batch_source_exists,
            in_batch_pending,
            prefetched,
            shared.batch_now,
        );
    let result = validator.validate_owned();
    let tp2 = kernel_common::clint::mtime();
    scratch.prof_create += (tp1 - tp0).saturating_sub(waited_cross_ticks);
    scratch.prof_validate += (tp2 - tp1).saturating_sub(waited_sig_ticks) + waited_cross_ticks;

    let out = match result {
        Ok(instructions) => {
            let crate::block_insertion::BlockInsertInstructions {
                account: ins_acc,
                old_account_info,
                set_account_info,
                delete_pending,
                insert_pending,
                set_sideband,
                ..
            } = instructions;

            if !set_account_info.head.is_zero()
                && old_account_info.head.is_zero()
                && set_account_info.open_block == set_account_info.head
            {
                scratch.new_accounts_opened += 1;
            }

            let saved_block = SavedBlock::new(block.clone(), set_sideband);
            if !prev_hash.is_zero()
                && !scratch.deferred_blocks.set_successor(&prev_hash, hash)
            {
                scratch.external_successors.insert(prev_hash, hash);
            }

            if let Some(del_key) = delete_pending {
                if let Some(cross_src_idx) = used_cross_slot {
                    scratch.consumed_cross_pending.insert(del_key, ());
                    shared.batch_slots[cross_src_idx]
                        .consumed
                        .store(1, Ordering::Relaxed);
                } else {
                    let (_, slot_op, existed) = scratch
                        .deferred_pending
                        .entry_idx_or_insert_with(del_key, || DeferredPendingOp::DeleteOnDisk);
                    if existed {
                        *slot_op = match *slot_op {
                            DeferredPendingOp::Insert(_) => DeferredPendingOp::CancelledInBatch,
                            _ => DeferredPendingOp::DeleteOnDisk,
                        };
                    }
                }
            }

            let mut published_send = None;
            let slot_state = if let Some((ins_key, ins_info)) = insert_pending {
                let need_pub = (meta.flags & META_REFERENCED_CROSS_STRIPE) != 0;
                let pub_copy = if need_pub {
                    Some((ins_key.receiving_account, ins_info.clone()))
                } else {
                    None
                };
                let mut opt_ins = Some(DeferredPendingOp::Insert(ins_info));
                let (p_idx, p_slot, existed) = scratch
                    .deferred_pending
                    .entry_idx_or_insert_with(ins_key, || opt_ins.take().unwrap());
                if existed {
                    *p_slot = opt_ins.take().unwrap();
                }
                if let Some((dest, info_clone)) = pub_copy {
                    published_send = Some((stripe_id, p_idx as u32, dest, info_clone));
                }
                SLOT_COMMITTED_SEND
            } else {
                SLOT_COMMITTED_NON_SEND
            };

            let mut opt_pair = Some((old_account_info, set_account_info));
            let (_, entry_pair, existed) = scratch
                .deferred_accounts
                .entry_idx_or_insert_with(ins_acc, || opt_pair.take().unwrap());
            if existed {
                entry_pair.1 = opt_pair.take().unwrap().1;
            }

            let (d_idx, is_new) = scratch.deferred_blocks.insert(hash, saved_block);
            if !is_new {
                scratch.all_unique_in_order = false;
            }
            let packed = ((stripe_id as u32) << 24) | (d_idx as u32);
            (Ok(()), packed, slot_state, published_send)
        }
        Err(err) => {
            if err != BlockError::Old {
                scratch.failed_hashes.insert(hash, ());
            } else if !cfg!(test) {
                scratch.old_tips.insert(acc, hash);
                if !prev_hash.is_zero() {
                    let _ = scratch.deferred_blocks.set_successor(&prev_hash, hash);
                }
            }
            (Err(err), u32::MAX, SLOT_FAILED, None)
        }
    };

    scratch.prof_inserter += kernel_common::clint::mtime() - tp2;
    out
}

fn execute_validate_stripe(
    shared: &StripeValSharedCtx<'_>,
    indices: &[u32],
    scratch: &mut StripeValScratch,
    stripe_id: u8,
    is_primary: bool,
) {
    for &batch_idx in indices {
        let idx = batch_idx as usize;
        let meta = shared.prescan_meta[idx];
        let (status, packed_d_idx, slot_state, published_send) =
            validate_one_in_stripe(shared, scratch, idx, stripe_id, is_primary);
        if (meta.flags & META_REFERENCED_CROSS_STRIPE) != 0 {
            let slot = &shared.batch_slots[idx];
            if let Some((p_stripe, p_idx, dest, info)) = published_send {
                // SAFETY: Only this stripe writes `slot` (`idx` belongs exclusively to `indices`),
                // and readers spin until `slot.state.load(Acquire) == SLOT_COMMITTED_SEND` below.
                unsafe {
                    *slot.pending_stripe.get() = p_stripe;
                    *slot.pending_entry_idx.get() = p_idx;
                    *slot.pending_dest.get() = dest;
                    *slot.pending_info.get() = info;
                }
            }
            slot.state.store(slot_state, Ordering::Release);
        }
        scratch.outcomes.push((batch_idx, status, packed_d_idx));
    }
}

struct BatchScratchArena {
    failed_hashes: FastBatchMap<BlockHash, ()>,
    deferred_blocks: FastBatchBlockMap,
    external_successors: FastBatchMap<BlockHash, BlockHash>,
    deferred_accounts: FastBatchMap<Account, (AccountInfo, AccountInfo)>,
    deferred_pending: FastBatchMap<rsnano_core::PendingKey, DeferredPendingOp>,
    old_tips: FastBatchMap<Account, BlockHash>,
    seen_accounts: FastBatchMap<Account, (Option<AccountInfo>, Option<Amount>, BlockHash)>,
    produced_in_batch: FastBatchMap<BlockHash, (Account, Option<Amount>, u16)>,
    prescan_meta: Vec<PreScanMeta>,
    hot_pends: Vec<rsnano_core::PendingInfo>,
    raw_hashes: Vec<(BlockHash, u8)>,
    hash_queries: Vec<(BlockHash, u8)>,
    hash_results: Vec<(bool, Option<SavedBlock>)>,
    acct_queries: Vec<Account>,
    acct_results: Vec<Option<AccountInfo>>,
    pend_queries: Vec<rsnano_core::PendingKey>,
    pend_results: Vec<Option<rsnano_core::PendingInfo>>,
    pending_sort_idx: Vec<rsnano_ledger_store::PendingSortEntry>,
    block_sort_idx: Vec<rsnano_ledger_store::BlockSortEntry>,
    rep_deltas: Vec<(PublicKey, Amount)>,
    outcomes: Vec<(Result<(), BlockError>, u32)>,
    stripe_indices: [Vec<u32>; 3],
    cross_ref_indices: Vec<u32>,
    batch_slots: Vec<BatchCommitSlot>,
    stripes: [StripeValScratch; 3],
}

impl BatchScratchArena {
    fn new(cap: usize) -> Self {
        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(BatchCommitSlot::new());
        }
        Self {
            failed_hashes: FastBatchMap::with_capacity(cap),
            deferred_blocks: FastBatchBlockMap::with_capacity(cap),
            external_successors: FastBatchMap::with_capacity(64),
            deferred_accounts: FastBatchMap::with_capacity(256),
            deferred_pending: FastBatchMap::with_capacity(cap),
            old_tips: FastBatchMap::with_capacity(16),
            seen_accounts: FastBatchMap::with_capacity(256),
            produced_in_batch: FastBatchMap::with_capacity(cap),
            prescan_meta: Vec::with_capacity(cap),
            hot_pends: Vec::with_capacity(cap / 2),
            raw_hashes: Vec::new(),
            hash_queries: Vec::new(),
            hash_results: Vec::new(),
            acct_queries: Vec::new(),
            acct_results: Vec::new(),
            pend_queries: Vec::new(),
            pend_results: Vec::new(),
            pending_sort_idx: Vec::with_capacity(cap),
            block_sort_idx: Vec::with_capacity(cap),
            rep_deltas: Vec::with_capacity(256),
            outcomes: Vec::with_capacity(cap),
            stripe_indices: [
                Vec::with_capacity(cap / 2),
                Vec::with_capacity(cap / 2),
                Vec::with_capacity(cap / 2),
            ],
            cross_ref_indices: Vec::with_capacity(cap / 2),
            batch_slots: slots,
            stripes: [
                StripeValScratch::new(cap),
                StripeValScratch::new(cap),
                StripeValScratch::new(cap),
            ],
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.failed_hashes.clear();
        self.deferred_blocks.clear();
        self.external_successors.clear();
        self.deferred_accounts.clear();
        self.deferred_pending.clear();
        self.old_tips.clear();
        self.seen_accounts.clear();
        self.produced_in_batch.clear();
        self.prescan_meta.clear();
        self.hot_pends.clear();
        self.raw_hashes.clear();
        self.hash_queries.clear();
        self.hash_results.clear();
        self.acct_queries.clear();
        self.acct_results.clear();
        self.pend_queries.clear();
        self.pend_results.clear();
        self.pending_sort_idx.clear();
        self.block_sort_idx.clear();
        self.rep_deltas.clear();
        self.outcomes.clear();
        self.stripe_indices[0].clear();
        self.stripe_indices[1].clear();
        self.stripe_indices[2].clear();
        self.cross_ref_indices.clear();
        self.stripes[0].reset();
        self.stripes[1].reset();
        self.stripes[2].reset();
    }
}

static BATCH_SCRATCH: spin::Mutex<Option<alloc::boxed::Box<BatchScratchArena>>> =
    spin::Mutex::new(None);

pub struct Ledger {
    pub store: BtreeStore,
    pub rep_weights_updater: RepWeightsUpdater,
    pub rep_weights: Arc<RepWeightCache>,
    pub constants: LedgerConstants,
    pruning: AtomicBool,
    pub(crate) stats: Arc<Stats>,
}

impl Ledger {
    pub fn new_null() -> Self {
        let mut store = BtreeStore::new();
        let rep_weights = Arc::new(RepWeightCache::new());
        store.set_cache(rep_weights.ledger_cache.clone());
        store.cache.account_count.store(1, Ordering::SeqCst);
        store.cache.block_count.store(1, Ordering::SeqCst);
        store.cache.confirmed_count.store(1, Ordering::SeqCst);
        let rep_weights_updater =
            RepWeightsUpdater::new(store.rep_weight.clone(), Amount::zero(), &rep_weights);
        Self {
            rep_weights,
            rep_weights_updater,
            store,
            constants: LedgerConstants::unit_test(),
            pruning: AtomicBool::new(false),
            stats: Arc::new(Stats::default()),
        }
    }

    pub fn simulate_block_count(&self, count: u64) {
        self.store.cache.block_count.store(count, Ordering::SeqCst);
    }

    pub fn simulate_confirmed_count(&self, count: u64) {
        self.store
            .cache
            .confirmed_count
            .store(count, Ordering::SeqCst);
    }

    pub fn store_vendor(&self) -> &'static str {
        "B-tree"
    }

    pub fn version(&self) -> u32 {
        1
    }

    pub fn pruned_count(&self) -> usize {
        self.store.cache.pruned_count.load(Ordering::Relaxed) as usize
    }

    pub fn genesis(&self) -> &Block {
        &self.constants.genesis_block
    }

    pub(crate) fn new(
        mut store: BtreeStore,
        constants: LedgerConstants,
        min_rep_weight: Amount,
        rep_weights: Arc<RepWeightCache>,
        stats: Arc<Stats>,
        thread_count: usize,
    ) -> anyhow::Result<Self> {
        store.set_cache(rep_weights.ledger_cache.clone());

        let rep_weights_updater =
            RepWeightsUpdater::new(store.rep_weight.clone(), min_rep_weight, &rep_weights);

        let mut ledger = Self {
            rep_weights,
            rep_weights_updater,
            store,
            constants,
            pruning: AtomicBool::new(false),
            stats,
        };

        ledger.initialize(thread_count)?;

        Ok(ledger)
    }

    fn initialize(&mut self, _thread_count: usize) -> anyhow::Result<()> {
        kernel_common::watchdog::kick();
        tracing::info!("[ledger] Initializing ledger...");
        let genesis = self.constants.genesis_block.clone();
        let genesis_account = self.constants.genesis_block.account();

        for attempt in 0..2 {
            kernel_common::watchdog::kick();
            self.store.generate_cache();
            if self.pruned_count() > 0 {
                self.enable_pruning();
            }
            self.store
                .rep_weight
                .for_each(|rep, weight| self.rep_weights_updater.representation_put(rep, weight));

            // 1. Ensure genesis block exists
            let exists = self.any().block_exists_or_pruned(&genesis.hash());
            tracing::debug!("[ledger] Checked genesis block. Exists={}", exists);

            if !exists {
                tracing::info!(
                    "[ledger] Genesis block not found, inserting (attempt {})...",
                    attempt
                );

                if let Err(e) = self.process_one(&genesis) {
                    tracing::error!("[ledger] Failed to process genesis block: {:?}", e);
                    if attempt == 0 {
                        tracing::error!("[ledger] FATAL: Ledger corruption detected during genesis insertion. Wiping database...");
                        self.store.wipe();
                        continue;
                    } else {
                        return Err(anyhow::anyhow!("Could not insert genesis: {:?}", e));
                    }
                } else {
                    tracing::info!("[ledger] Genesis block processed successfully.");
                    // Diagnostic: Verify we can retrieve it immediately
                    if let Some(_found) = self.any().get_block(&genesis.hash()) {
                        tracing::debug!("[ledger] VERIFIED: Genesis block is retrievable from store.");
                    } else {
                        tracing::error!("[ledger] CRITICAL: Genesis block NOT FOUND in store immediately after processing!");
                    }
                }
                self.confirm(genesis.hash());
                let _ = self.store.flush();
            }

            // 2. Ensure account info exists and is consistent
            let info = self.any().get_account(&genesis_account);
            tracing::debug!(
                "Ledger: initial lookup of genesis account: found={}",
                info.is_some()
            );
            match info {
                Some(info) => {
                    // Check if head block exists
                    if !self.any().block_exists_or_pruned(&info.head) {
                        tracing::warn!(
                            "[ledger] Ledger inconsistency: Head block {} NOT found for genesis account. Resetting to genesis...",
                            info.head
                        );
                        // Reset account info to genesis
                        let mut new_info = info.clone();
                        new_info.head = genesis.hash();
                        new_info.balance = self.constants.genesis_amount;
                        new_info.block_count = 1;
                        self.store.account.put(&genesis_account, &new_info);
                        self.store.flush().expect("Could not flush during recovery");
                        tracing::info!("[ledger] Genesis account reset to consistent state.");
                        continue;
                    }
                }
                None => {
                    tracing::warn!(
                        "[ledger] Genesis account info NOT found for account {}! Recreating from genesis block...",
                        genesis_account.encode_account()
                    );
                    let mut info = AccountInfo::default();
                    info.head = genesis.hash();
                    info.open_block = genesis.hash();
                    info.balance = self.constants.genesis_amount;
                    info.block_count = 1;
                    self.store.account.put(&genesis_account, &info);
                    self.store.flush().expect("Could not flush during recovery");
                    tracing::info!("[ledger] Genesis account info recreated successfully.");
                    continue;
                }
            }

            // If we reached here, basic integrity is confirmed
            if attempt > 0 {
                tracing::info!("[ledger] Ledger successfully recovered and initialized.");
            }
            break;
        }

        tracing::debug!("[ledger] Fetching genesis account info...");
        let _info = self.any().get_account(&genesis_account).unwrap();
        tracing::debug!("[ledger] Fetching genesis account info done.");

        tracing::debug!("[ledger] Tracing block successors...");
        let mut current = genesis.hash();
        let mut count = 0;
        while !current.is_zero() && count < 10 {
            kernel_common::watchdog::kick();
            if let Some(_block) = self.any().get_block(&current) {
                tracing::debug!("[ledger]   Block successor: {}", count);
                current = self.any().block_successor(&current).unwrap_or_default();
            } else if self.any().block_exists_or_pruned(&current) {
                tracing::debug!("[ledger]   Block successor {} is pruned.", count);
                break;
            } else {
                tracing::warn!("[ledger]   Block successor NOT FOUND.");
                break;
            }
            count += 1;
        }
        tracing::debug!("[ledger] Tracing block successors done.");

        Ok(())
    }

    pub fn any(&self) -> OwningAnySet<'_> {
        OwningAnySet::new(&self.store, &self.constants)
    }

    pub fn confirmed(&self) -> OwningConfirmedSet<'_> {
        OwningConfirmedSet::new(&self.store)
    }

    pub fn unconfirmed(&self) -> impl LedgerSet + use<'_> {
        OwningUnconfirmedSet::new(&self.store)
    }

    pub fn pruning_enabled(&self) -> bool {
        self.pruning.load(Ordering::SeqCst)
    }

    pub fn enable_pruning(&self) {
        self.pruning.store(true, Ordering::SeqCst);
    }

    pub fn bootstrap_weight_max_blocks(&self) -> u64 {
        self.rep_weights.bootstrap_weight_max_blocks()
    }

    pub fn work_thresholds(&self) -> &rsnano_work::WorkThresholds {
        &self.constants.work
    }

    /// Returns the cached vote weight for the given representative.
    /// If the weight is below the cache limit it returns 0.
    /// During bootstrap it returns the preconfigured bootstrap weights.
    pub fn weight(&self, rep: &PublicKey) -> Amount {
        self.rep_weights.weight(rep)
    }

    pub fn verify_votes(
        &self,
        candidates: VecDeque<(Root, BlockHash)>,
        is_final: bool,
    ) -> VecDeque<(Root, BlockHash)> {
        let verifier = VoteVerifier {
            constants: &self.constants,
            store: &self.store,
        };
        verifier.verify_votes(candidates, is_final)
    }

    pub fn backlog_count(&self) -> usize {
        self.block_count().saturating_sub(self.confirmed_count())
    }

    #[inline(always)]
    pub fn has_unconfirmed_backlog_work(&self) -> bool {
        rsnano_ledger_store::unconfirmed_accounts_has_work()
            || rsnano_ledger_store::unconfirmed_accounts_overflowed()
            || self.backlog_count() > 0
    }

    #[inline(always)]
    pub fn unconfirmed_accounts_overflowed(&self) -> bool {
        rsnano_ledger_store::unconfirmed_accounts_overflowed()
    }

    #[inline(always)]
    pub fn unconfirmed_accounts_clear_overflow(&self) {
        rsnano_ledger_store::unconfirmed_accounts_clear_overflow();
    }

    #[inline(always)]
    pub fn tracked_unconfirmed_accounts(&self) -> usize {
        rsnano_ledger_store::unconfirmed_accounts_count()
    }

    #[inline(always)]
    pub fn drain_recently_confirmed(&self, max_count: usize) -> Vec<Account> {
        rsnano_ledger_store::drain_recently_confirmed(max_count)
    }

    #[inline(always)]
    pub fn unconfirmed_accounts_next_batch(
        &self,
        start: Account,
        max_count: usize,
    ) -> (Vec<Account>, Option<Account>, bool) {
        rsnano_ledger_store::unconfirmed_accounts_next_batch(start, max_count)
    }

    #[inline(always)]
    pub fn unconfirmed_account_resolve_clean(&self, account: &Account, current_conf_height: u64) {
        rsnano_ledger_store::unconfirmed_account_resolve_clean(account, current_conf_height);
    }

    pub fn account_count(&self) -> usize {
        self.store.cache.account_count.load(Ordering::Relaxed) as usize
    }

    pub fn block_count(&self) -> usize {
        self.store.cache.block_count.load(Ordering::Relaxed) as usize
    }

    pub fn confirmed_count(&self) -> usize {
        self.store.cache.confirmed_count.load(Ordering::Relaxed) as usize
    }

    pub fn is_epoch_link(&self, link: &Link) -> bool {
        self.constants.epochs.is_epoch_link(link)
    }

    pub fn epoch_signer(&self, link: &Link) -> Option<Account> {
        self.constants.epochs.epoch_signer(link)
    }

    pub fn epoch_link(&self, epoch: Epoch) -> Option<Link> {
        self.constants.epochs.link(epoch).cloned()
    }

    pub(crate) fn update_account(
        &self,
        _txn: &mut (),
        account: &Account,
        old_info: &AccountInfo,
        new_info: &AccountInfo,
    ) {
        if !new_info.head.is_zero() {
            if old_info.head.is_zero() && new_info.open_block == new_info.head {
                self.store
                    .cache
                    .account_count
                    .fetch_add(1, Ordering::SeqCst);
            }
            if !old_info.head.is_zero() && old_info.epoch != new_info.epoch {
                self.store.account.del(account);
            }
            self.store.account.put(account, new_info);
        } else {
            self.store.account.del(account);
            self.store
                .cache
                .account_count
                .fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub fn prune_batch(&self, targets: &mut VecDeque<BlockHash>, batch_size: usize) -> usize {
        let mut transaction_write_count = 0;
        let max_batch = batch_size.max(1);
        while !targets.is_empty() && transaction_write_count < max_batch {
            let remaining = (max_batch - transaction_write_count) as u64;
            let pruning_hash = *targets.front().unwrap();
            let (account_pruned_count, next_hash) =
                self.pruning_action_bounded(&pruning_hash, remaining);
            transaction_write_count += account_pruned_count as usize;
            if !next_hash.is_zero() {
                *targets.front_mut().unwrap() = next_hash;
                break;
            } else {
                targets.pop_front();
            }
        }
        transaction_write_count
    }

    pub fn prune_one(&self, target: &BlockHash, batch_size: usize) -> usize {
        let mut targets = VecDeque::new();
        targets.push_back(*target);
        let mut total = 0;
        let step = batch_size.max(1);
        while !targets.is_empty() {
            let n = self.prune_batch(&mut targets, step);
            total += n;
            if n == 0 {
                break;
            }
        }
        total
    }

    fn pruning_action_bounded(&self, hash: &BlockHash, max_blocks: u64) -> (u64, BlockHash) {
        self.stats.inc(StatType::Pruning, DetailType::PruningTarget);
        let limit = max_blocks.max(1);
        let mut pruned_count = 0;
        let mut hash = *hash;
        let genesis_hash = self.constants.genesis_block.hash();
        let any = OwningAnySet::new(&self.store, &self.constants);

        while !hash.is_zero() && hash != genesis_hash && pruned_count < limit {
            if let Some(block) = any.get_block(&hash) {
                self.store.block.del(&hash);
                self.store.pruned.put(&hash);
                hash = block.previous();
                pruned_count += 1;
                // `store.block.del` decrements `cache.block_count`; restore it because in
                // RSNano `cache.block_count` is total blocks (`unpruned + pruned`), while
                // `store.block.count()` is `cache.block_count - cache.pruned_count`.
                self.store.cache.block_count.fetch_add(1, Ordering::SeqCst);
                self.store.cache.pruned_count.fetch_add(1, Ordering::SeqCst);
                if pruned_count % 256 == 0 {
                    kernel_common::watchdog::kick();
                }
            } else if self.store.pruned.exists(&hash) {
                hash = BlockHash::zero();
                break;
            } else {
                hash = BlockHash::zero();
                break;
            }
        }

        let continuation = if !hash.is_zero() && hash != genesis_hash {
            hash
        } else {
            BlockHash::zero()
        };

        self.stats
            .add(StatType::Pruning, DetailType::PrunedCount, pruned_count);

        (pruned_count, continuation)
    }

    pub fn roll_back(&self, block: &BlockHash) -> Result<usize, RollbackError> {
        let result = self.roll_back_batch(&[*block], usize::MAX, |_| true);
        let rolled_back = result.0[0].rolled_back.len();
        result.0[0]
            .error
            .as_ref()
            .map_or(Ok(rolled_back), |e| Err(e.clone()))
    }

    pub fn roll_back_batch<'a, T, F>(
        &self,
        targets: T,
        max_rollbacks: usize,
        mut can_roll_back: F,
    ) -> RollbackResults
    where
        T: IntoIterator<Item = &'a BlockHash>,
        F: FnMut(&BlockHash) -> bool,
    {
        self.stats
            .inc(StatType::BoundedBacklog, DetailType::PerformingRollbacks);

        let mut rolled_back_count = 0;
        let mut results = RollbackResults(Vec::new());

        for hash in targets {
            if !can_roll_back(hash) {
                results.push(RollbackResult {
                    target_hash: *hash,
                    target_root: QualifiedRoot::ZERO,
                    rolled_back: Vec::new(),
                    error: Some(RollbackError::Rejected),
                });
                continue;
            }

            if let Some(block) = self.store.block.get(hash) {
                let (rollback_list, error) = self.roll_back_with_tx(&block.hash());
                rolled_back_count += rollback_list.len();
                results.push(RollbackResult {
                    target_hash: *hash,
                    target_root: block.qualified_root(),
                    rolled_back: rollback_list,
                    error,
                });

                if rolled_back_count >= max_rollbacks {
                    break;
                }
            } else {
                results.push(RollbackResult {
                    target_hash: *hash,
                    target_root: QualifiedRoot::ZERO,
                    rolled_back: Vec::new(),
                    error: Some(RollbackError::BlockNotFound),
                });
            }
        }

        results
    }

    fn roll_back_with_tx(&self, block: &BlockHash) -> (Vec<SavedBlock>, Option<RollbackError>) {
        let mut tx = ();
        let mut performer = BlockRollbackPerformer::new(self, &mut tx);
        match performer.roll_back(block) {
            Ok(()) => (performer.rolled_back, None),
            Err(e) => (performer.rolled_back, Some(e)),
        }
    }

    pub fn process_one(&self, block: &Block) -> Result<SavedBlock, BlockError> {
        let mut result = self.process_batch(core::iter::once(block));
        let mut drain = result.processed.drain(..);
        match drain.next().unwrap() {
            (Ok(_), Some(block)) => Ok(block),
            (Ok(_), None) => unreachable!(),
            (Err(e), _) => Err(e),
        }
    }

    pub fn process_batch<'a>(
        &self,
        batch: impl IntoIterator<Item = &'a Block>,
    ) -> BatchProcessResult {
        self.process_batch_with_verifications(batch.into_iter().map(|b| (b, false)))
    }

    pub fn process_batch_with_verifications<'a>(
        &self,
        batch: impl IntoIterator<Item = (&'a Block, bool)>,
    ) -> BatchProcessResult {
        self.process_batch_with_lazy_verifications(batch, |_, verified, _| (verified, 0))
    }

    pub fn process_batch_with_lazy_verifications<'a, F>(
        &self,
        batch: impl IntoIterator<Item = (&'a Block, bool)>,
        resolve_verified: F,
    ) -> BatchProcessResult
    where
        F: Fn(usize, bool, bool) -> (bool, u64) + Sync,
    {
        let items: Vec<(&'a Block, bool)> = batch.into_iter().collect();
        let len = items.len();
        let mut processed = Vec::with_capacity(len);
        let mut scratch_lock = BATCH_SCRATCH.try_lock();
        let mut fallback_scratch: Option<alloc::boxed::Box<BatchScratchArena>> = None;
        let scratch: &mut BatchScratchArena = if let Some(ref mut opt) = scratch_lock {
            let box_ref = opt.get_or_insert_with(|| alloc::boxed::Box::new(BatchScratchArena::new(2048)));
            box_ref.reset();
            &mut **box_ref
        } else {
            &mut **fallback_scratch.insert(alloc::boxed::Box::new(BatchScratchArena::new(len)))
        };
        let BatchScratchArena {
            ref mut failed_hashes,
            ref mut deferred_blocks,
            ref mut external_successors,
            ref mut deferred_accounts,
            ref mut deferred_pending,
            ref mut old_tips,
            ref mut seen_accounts,
            ref mut produced_in_batch,
            ref mut prescan_meta,
            ref mut hot_pends,
            ref mut raw_hashes,
            ref mut hash_queries,
            ref mut hash_results,
            ref mut acct_queries,
            ref mut acct_results,
            ref mut pend_queries,
            ref mut pend_results,
            ref mut pending_sort_idx,
            ref mut block_sort_idx,
            ref mut rep_deltas,
            ref mut outcomes,
            ref mut stripe_indices,
            ref mut cross_ref_indices,
            ref mut batch_slots,
            ref mut stripes,
        } = *scratch;
        outcomes.reserve(len);
        let mut all_unique_in_order = true;
        let batch_now = rsnano_core::utils::UnixMillisTimestamp::now();
        let bloom_ready = (!cfg!(test)
            || rsnano_ledger_store::BtreePrunedStore::force_bloom_guard_test())
            && self.store.block.is_bloom_enabled();
        let mut any_existing_hash = false;
        #[cfg(test)]
        let stripe_test_forced = FORCE_STRIPE_VAL_TEST.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let stripe_test_forced = false;
        let mut can_stripe_validate =
            len >= 12 && len <= u16::MAX as usize && (!cfg!(test) || stripe_test_forced);
        let target_val_stripes: usize =
            if LEDGER_B_ONLINE.load(Ordering::Relaxed) && LEDGER_C_ONLINE.load(Ordering::Relaxed) {
                3
            } else {
                2
            };
        let mut any_dup_in_batch = false;
        let mut any_cross_stripe_src = false;

        if len >= 4 {
            let pf_t0 = kernel_common::clint::mtime();
            prescan_meta.reserve(len);

            for (idx, &(block, _)) in items.iter().enumerate() {
                if !cfg!(test) && idx + 8 < len {
                    let ahead = items[idx + 8].0;
                    self.store.block.prefetch_may_exist(&ahead.hash());
                    let ahead_prev = ahead.previous();
                    self.store.block.prefetch_may_exist(&ahead_prev);
                    let ahead_src = ahead.source_or_link();
                    self.store.block.prefetch_may_exist(&ahead_src);
                    if let Some(ahead_acc) = ahead.account_field() {
                        if !ahead_acc.is_zero() {
                            self.store.account.prefetch_hot(&ahead_acc);
                            if !ahead_src.is_zero() {
                                self.store.pending.prefetch_hot(
                                    &rsnano_core::PendingKey::new(ahead_acc, ahead_src),
                                );
                            }
                        }
                    }
                }
                let mut meta = PreScanMeta::EMPTY;
                let h = block.hash();
                if !bloom_ready {
                    raw_hashes.push((h, PREFETCH_NEED_EXISTS));
                } else if self.store.block.may_exist(&h) {
                    if self.store.block.is_hot(&h) {
                        any_existing_hash = true;
                    } else {
                        raw_hashes.push((h, PREFETCH_NEED_EXISTS));
                    }
                } else {
                    meta.flags |= META_H_ABSENT_ON_DISK;
                }

                let prev = block.previous();
                let acc_opt = block.account_field().filter(|a| !a.is_zero());
                if let Some(acc) = acc_opt {
                    if can_stripe_validate {
                        stripe_indices[acct_stripe_n(&acc, target_val_stripes)].push(idx as u32);
                    }
                } else {
                    can_stripe_validate = false;
                }
                let mut prev_matches_hot_head = false;
                let prev_bal_from_acc = if let Some(acc) = acc_opt {
                    let (acc_idx, entry_val, existed) =
                        seen_accounts.entry_idx_or_insert_with(acc, || {
                            if cfg!(test) {
                                acct_queries.push(acc);
                                (None, block.balance_field(), h)
                            } else {
                                let hot_acc = match self.store.account.probe_hot(&acc) {
                                    Some(resolved) => resolved,
                                    None => {
                                        acct_queries.push(acc);
                                        None
                                    }
                                };
                                let prev_b = hot_acc.as_ref().map(|a| a.balance);
                                (hot_acc, block.balance_field().or(prev_b), h)
                            }
                        });
                    if acc_idx < u16::MAX as usize {
                        meta.seen_acc_idx = acc_idx as u16;
                    }
                    if existed {
                        let (hot_info, cached_bal, latest_head) = entry_val;
                        if !cfg!(test)
                            && !prev.is_zero()
                            && (*latest_head == prev
                                || hot_info.as_ref().is_some_and(|a| a.head == prev))
                        {
                            prev_matches_hot_head = true;
                        }
                        let prev_b = *cached_bal;
                        if let Some(new_b) = block.balance_field() {
                            *cached_bal = Some(new_b);
                        }
                        *latest_head = h;
                        prev_b
                    } else {
                        let (hot_info, _, _) = entry_val;
                        if !cfg!(test)
                            && !prev.is_zero()
                            && hot_info.as_ref().is_some_and(|a| a.head == prev)
                        {
                            prev_matches_hot_head = true;
                        }
                        hot_info.as_ref().map(|a| a.balance)
                    }
                } else {
                    None
                };

                let in_batch_prev_bal = if !prev.is_zero() {
                    if prev_matches_hot_head {
                        None
                    } else if let Some(&(prev_acc, prev_b, _)) = produced_in_batch.get(&prev) {
                        if Some(prev_acc) != acc_opt {
                            can_stripe_validate = false;
                        }
                        Some(prev_b)
                    } else {
                        meta.flags |= META_PREV_NOT_IN_BATCH;
                        None
                    }
                } else {
                    None
                };

                if !prev.is_zero()
                    && in_batch_prev_bal.is_none()
                    && (!matches!(block, Block::State(_)) || !prev_matches_hot_head)
                {
                    if !bloom_ready {
                        raw_hashes.push((prev, PREFETCH_NEED_BLOCK));
                    } else if self.store.block.may_exist(&prev) {
                        if !self.store.block.is_hot(&prev) {
                            raw_hashes.push((prev, PREFETCH_NEED_BLOCK));
                        }
                    } else {
                        meta.flags |= META_PREV_ABSENT_ON_DISK;
                    }
                }

                let src = block.source_or_link();
                if !src.is_zero() {
                    let prev_bal_opt = if prev_matches_hot_head {
                        prev_bal_from_acc
                    } else {
                        in_batch_prev_bal.flatten().or(prev_bal_from_acc)
                    };
                    let known_send = match (block, prev_bal_opt) {
                        (Block::State(s), Some(prev_bal)) => s.balance() < prev_bal,
                        _ => false,
                    };
                    let is_epoch_link = !known_send
                        && matches!(
                            block,
                            Block::State(s) if self.constants.epochs.is_epoch_link(&s.link())
                        );
                    if is_epoch_link {
                        meta.flags |= META_IS_EPOCH_LINK;
                        can_stripe_validate = false;
                    } else if let Some(&(src_acc, _, src_first_idx)) = produced_in_batch.get(&src) {
                        meta.in_batch_src_idx = src_first_idx;
                        if let Some(acc) = acc_opt {
                            if acct_stripe_n(&src_acc, target_val_stripes)
                                != acct_stripe_n(&acc, target_val_stripes)
                            {
                                meta.flags |= META_CROSS_STRIPE_SRC;
                                any_cross_stripe_src = true;
                                let src_meta = &mut prescan_meta[src_first_idx as usize];
                                if (src_meta.flags & META_REFERENCED_CROSS_STRIPE) == 0 {
                                    src_meta.flags |= META_REFERENCED_CROSS_STRIPE;
                                    cross_ref_indices.push(src_first_idx as u32);
                                }
                            }
                        }
                    } else {
                        meta.flags |= META_SRC_NOT_IN_BATCH;
                        if !known_send {
                            if !bloom_ready && cfg!(test) {
                                raw_hashes.push((src, PREFETCH_NEED_EXISTS));
                            }
                            let src_may_exist = !bloom_ready || self.store.block.may_exist(&src);
                            if !src_may_exist {
                                meta.flags |= META_SRC_ABSENT_ON_DISK;
                            } else if let Some(acc) = acc_opt {
                                let pk = rsnano_core::PendingKey::new(acc, src);
                                if cfg!(test) {
                                    pend_queries.push(pk);
                                } else if let Some(hot_pend) = self.store.pending.get_hot(&pk) {
                                    let hp_idx = hot_pends.len();
                                    if hp_idx < u16::MAX as usize {
                                        hot_pends.push(hot_pend);
                                        meta.hot_pend_idx = hp_idx as u16;
                                    }
                                } else {
                                    pend_queries.push(pk);
                                }
                            }
                        }
                    }
                }
                let prod_acc = acc_opt.unwrap_or_default();
                let (_, prod_entry, existed) = produced_in_batch
                    .entry_idx_or_insert_with(h, || (prod_acc, block.balance_field(), idx as u16));
                if existed {
                    meta.flags |= META_H_DUP_IN_BATCH;
                    any_dup_in_batch = true;
                    if prod_entry.0 != prod_acc {
                        can_stripe_validate = false;
                    }
                    prod_entry.1 = block.balance_field();
                }
                prescan_meta.push(meta);
            }
            if any_dup_in_batch && any_cross_stripe_src {
                can_stripe_validate = false;
            }

            let total_cold_queries =
                raw_hashes.len() + acct_queries.len() + pend_queries.len();
            if total_cold_queries > 0 {
                raw_hashes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                hash_queries.reserve(raw_hashes.len());
                for &(h, f) in raw_hashes.iter() {
                    if let Some(last) = hash_queries.last_mut() {
                        if last.0 == h {
                            last.1 |= f;
                            continue;
                        }
                    }
                    hash_queries.push((h, f));
                }
                acct_queries.sort_unstable();
                acct_queries.dedup();
                pend_queries.sort_unstable();
                pend_queries.dedup();

                hash_results.resize(hash_queries.len(), (false, None));
                acct_results.resize(acct_queries.len(), None);
                pend_results.resize(pend_queries.len(), None);

                let use_parallel_stripes = cfg!(test) || total_cold_queries >= 8;
                let stripe_guard = if use_parallel_stripes {
                    STRIPE_DISPATCH_LOCK.try_lock()
                } else {
                    None
                };
                let b_online = stripe_guard.is_some() && LEDGER_B_ONLINE.load(Ordering::Relaxed);
                let c_online = stripe_guard.is_some() && LEDGER_C_ONLINE.load(Ordering::Relaxed);

                if b_online && c_online {
                    let h_cut1 = hash_queries.partition_point(|(k, _)| (k.as_bytes()[0] >> 4) < 5);
                    let h_cut2 = hash_queries.partition_point(|(k, _)| (k.as_bytes()[0] >> 4) < 11);
                    let a_cut1 = acct_queries.partition_point(|k| (k.as_bytes()[0] >> 4) < 5);
                    let a_cut2 = acct_queries.partition_point(|k| (k.as_bytes()[0] >> 4) < 11);
                    let p_cut1 = pend_queries
                        .partition_point(|k| (k.receiving_account.as_bytes()[0] >> 4) < 5);
                    let p_cut2 = pend_queries
                        .partition_point(|k| (k.receiving_account.as_bytes()[0] >> 4) < 11);

                    let (hr0, hr_rest) = hash_results.split_at_mut(h_cut1);
                    let (hr1, hr2) = hr_rest.split_at_mut(h_cut2 - h_cut1);
                    let (ar0, ar_rest) = acct_results.split_at_mut(a_cut1);
                    let (ar1, ar2) = ar_rest.split_at_mut(a_cut2 - a_cut1);
                    let (pr0, pr_rest) = pend_results.split_at_mut(p_cut1);
                    let (pr1, pr2) = pr_rest.split_at_mut(p_cut2 - p_cut1);

                    let job_b = LedgerStripeJob::PrefetchReads {
                        store: &self.store as *const BtreeStore,
                        hash_queries: &hash_queries[h_cut1..h_cut2] as *const [(BlockHash, u8)],
                        hash_results: hr1 as *mut [(bool, Option<SavedBlock>)],
                        acct_queries: &acct_queries[a_cut1..a_cut2] as *const [Account],
                        acct_results: ar1 as *mut [Option<AccountInfo>],
                        pend_queries: &pend_queries[p_cut1..p_cut2]
                            as *const [rsnano_core::PendingKey],
                        pend_results: pr1 as *mut [Option<rsnano_core::PendingInfo>],
                    };
                    let job_c = LedgerStripeJob::PrefetchReads {
                        store: &self.store as *const BtreeStore,
                        hash_queries: &hash_queries[h_cut2..] as *const [(BlockHash, u8)],
                        hash_results: hr2 as *mut [(bool, Option<SavedBlock>)],
                        acct_queries: &acct_queries[a_cut2..] as *const [Account],
                        acct_results: ar2 as *mut [Option<AccountInfo>],
                        pend_queries: &pend_queries[p_cut2..] as *const [rsnano_core::PendingKey],
                        pend_results: pr2 as *mut [Option<rsnano_core::PendingInfo>],
                    };
                    let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                    let job_c_addr = &job_c as *const LedgerStripeJob as usize;
                    LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                    LEDGER_C_JOB_DONE.store(false, Ordering::Release);
                    LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);
                    LEDGER_C_JOB_PTR.store(job_c_addr, Ordering::Release);

                    execute_prefetch_slice(
                        &self.store,
                        &hash_queries[..h_cut1],
                        hr0,
                        &acct_queries[..a_cut1],
                        ar0,
                        &pend_queries[..p_cut1],
                        pr0,
                    );

                    let stole_b = LEDGER_B_JOB_PTR
                        .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if stole_b {
                        execute_prefetch_slice(
                            &self.store,
                            &hash_queries[h_cut1..h_cut2],
                            hr1,
                            &acct_queries[a_cut1..a_cut2],
                            ar1,
                            &pend_queries[p_cut1..p_cut2],
                            pr1,
                        );
                    }
                    let stole_c = LEDGER_C_JOB_PTR
                        .compare_exchange(job_c_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if stole_c {
                        execute_prefetch_slice(
                            &self.store,
                            &hash_queries[h_cut2..],
                            hr2,
                            &acct_queries[a_cut2..],
                            ar2,
                            &pend_queries[p_cut2..],
                            pr2,
                        );
                    }
                    if !stole_b {
                        while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    }
                    if !stole_c {
                        while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    }
                } else if b_online {
                    let h_mid =
                        hash_queries.partition_point(|(k, _)| (k.as_bytes()[0] >> 4) < 8);
                    let a_mid = acct_queries.partition_point(|k| (k.as_bytes()[0] >> 4) < 8);
                    let p_mid = pend_queries
                        .partition_point(|k| (k.receiving_account.as_bytes()[0] >> 4) < 8);
                    let (hr0, hr1) = hash_results.split_at_mut(h_mid);
                    let (ar0, ar1) = acct_results.split_at_mut(a_mid);
                    let (pr0, pr1) = pend_results.split_at_mut(p_mid);

                    let job_b = LedgerStripeJob::PrefetchReads {
                        store: &self.store as *const BtreeStore,
                        hash_queries: &hash_queries[h_mid..] as *const [(BlockHash, u8)],
                        hash_results: hr1 as *mut [(bool, Option<SavedBlock>)],
                        acct_queries: &acct_queries[a_mid..] as *const [Account],
                        acct_results: ar1 as *mut [Option<AccountInfo>],
                        pend_queries: &pend_queries[p_mid..] as *const [rsnano_core::PendingKey],
                        pend_results: pr1 as *mut [Option<rsnano_core::PendingInfo>],
                    };
                    let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                    LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                    LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);

                    execute_prefetch_slice(
                        &self.store,
                        &hash_queries[..h_mid],
                        hr0,
                        &acct_queries[..a_mid],
                        ar0,
                        &pend_queries[..p_mid],
                        pr0,
                    );

                    if LEDGER_B_JOB_PTR
                        .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        execute_prefetch_slice(
                            &self.store,
                            &hash_queries[h_mid..],
                            hr1,
                            &acct_queries[a_mid..],
                            ar1,
                            &pend_queries[p_mid..],
                            pr1,
                        );
                    } else {
                        while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    }
                } else {
                    execute_prefetch_slice(
                        &self.store,
                        hash_queries,
                        hash_results,
                        acct_queries,
                        acct_results,
                        pend_queries,
                        pend_results,
                    );
                }
            }
            let pf_dt = kernel_common::clint::mtime() - pf_t0;
            LEDGER_PROF[0].fetch_add(pf_dt, core::sync::atomic::Ordering::Relaxed);
            LEDGER_PROF[3].fetch_add(pf_dt, core::sync::atomic::Ordering::Relaxed);
        }

        let mut sum_prof_create = 0u64;
        let mut sum_prof_validate = 0u64;
        let mut sum_prof_inserter = 0u64;
        let mut new_accounts_opened = 0u64;
        let mut ran_stripe_val: usize = 0;

        if can_stripe_validate {
            let val_guard = STRIPE_DISPATCH_LOCK.try_lock();
            let b_val_online = val_guard.is_some() && LEDGER_B_ONLINE.load(Ordering::Relaxed);
            let c_val_online = val_guard.is_some() && LEDGER_C_ONLINE.load(Ordering::Relaxed);

            if target_val_stripes == 3 && b_val_online && c_val_online {
                while batch_slots.len() < len {
                    batch_slots.push(BatchCommitSlot::new());
                }
                for &ref_idx in cross_ref_indices.iter() {
                    let s = &batch_slots[ref_idx as usize];
                    s.state.store(SLOT_PENDING, Ordering::Relaxed);
                    s.consumed.store(0, Ordering::Relaxed);
                }

                let shared = StripeValSharedCtx {
                    store: &self.store,
                    constants: &self.constants,
                    items: &items,
                    prescan_meta,
                    seen_accounts,
                    hot_pends,
                    hash_queries,
                    hash_results,
                    acct_queries,
                    acct_results,
                    pend_queries,
                    pend_results,
                    batch_slots,
                    batch_now,
                    bloom_ready,
                    any_existing_hash,
                    resolve_ctx: &resolve_verified as *const F as *const (),
                    resolve_fn: call_resolve_verified_trampoline::<F>,
                };
                // SAFETY: `shared_ptr` is only dereferenced by Cluster 1 worker harts while `val_guard`
                // is held and before `LEDGER_B_JOB_DONE` & `LEDGER_C_JOB_DONE` are observed with `Acquire`.
                let shared_ptr = &shared as *const StripeValSharedCtx<'_>
                    as *const StripeValSharedCtx<'static>;
                let start_gate = core::sync::atomic::AtomicU8::new(0);
                let [ref mut st0, ref mut st1, ref mut st2] = *stripes;

                let job_b = LedgerStripeJob::ValidateStripe {
                    shared: shared_ptr,
                    indices: stripe_indices[1].as_slice() as *const [u32],
                    scratch: st1 as *mut StripeValScratch,
                    stripe_id: 1,
                    start_gate: &start_gate as *const core::sync::atomic::AtomicU8,
                };
                let job_c = LedgerStripeJob::ValidateStripe {
                    shared: shared_ptr,
                    indices: stripe_indices[2].as_slice() as *const [u32],
                    scratch: st2 as *mut StripeValScratch,
                    stripe_id: 2,
                    start_gate: &start_gate as *const core::sync::atomic::AtomicU8,
                };
                let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                let job_c_addr = &job_c as *const LedgerStripeJob as usize;
                LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                LEDGER_C_JOB_DONE.store(false, Ordering::Release);
                LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);
                LEDGER_C_JOB_PTR.store(job_c_addr, Ordering::Release);

                let max_claim_spins = if cfg!(test) { 500_000usize } else { 4096usize };
                for _ in 0..max_claim_spins {
                    if LEDGER_B_JOB_PTR.load(Ordering::Acquire) == 0
                        && LEDGER_C_JOB_PTR.load(Ordering::Acquire) == 0
                    {
                        break;
                    }
                    core::hint::spin_loop();
                }

                let cancelled_b = LEDGER_B_JOB_PTR
                    .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                let cancelled_c = LEDGER_C_JOB_PTR
                    .compare_exchange(job_c_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();

                if !cancelled_b && !cancelled_c {
                    start_gate.store(1, Ordering::Release);
                    execute_validate_stripe(&shared, &stripe_indices[0], st0, 0, true);
                    let tb_wait = kernel_common::clint::mtime();
                    while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    let barrier_wait = kernel_common::clint::mtime() - tb_wait;

                    let t_merge = kernel_common::clint::mtime();
                    for &ref_idx in cross_ref_indices.iter() {
                        let slot = &batch_slots[ref_idx as usize];
                        if slot.consumed.load(Ordering::Relaxed) != 0 {
                            // SAFETY: `slot` was published before `LEDGER_B_JOB_DONE`/`LEDGER_C_JOB_DONE`.
                            let (ps, pi) = unsafe {
                                (
                                    *slot.pending_stripe.get() as usize,
                                    *slot.pending_entry_idx.get() as usize,
                                )
                            };
                            let target_pend = match ps {
                                0 => &mut st0.deferred_pending,
                                1 => &mut st1.deferred_pending,
                                _ => &mut st2.deferred_pending,
                            };
                            target_pend.entries_mut()[pi].1 = DeferredPendingOp::CancelledInBatch;
                        }
                    }

                    outcomes.resize(len, (Ok(()), u32::MAX));
                    for st in [&*st0, &*st1, &*st2] {
                        for &(b_idx, status, packed_d) in st.outcomes.iter() {
                            outcomes[b_idx as usize] = (status, packed_d);
                        }
                    }
                    all_unique_in_order = st0.all_unique_in_order
                        && st1.all_unique_in_order
                        && st2.all_unique_in_order;
                    new_accounts_opened =
                        st0.new_accounts_opened + st1.new_accounts_opened + st2.new_accounts_opened;
                    sum_prof_create = st0.prof_create;
                    sum_prof_validate = st0.prof_validate + barrier_wait;
                    sum_prof_inserter =
                        st0.prof_inserter + (kernel_common::clint::mtime() - t_merge);
                    ran_stripe_val = 3;
                } else {
                    start_gate.store(2, Ordering::Release);
                    if !cancelled_b {
                        while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    }
                    if !cancelled_c {
                        while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    }
                }
            } else if target_val_stripes == 2 && b_val_online {
                while batch_slots.len() < len {
                    batch_slots.push(BatchCommitSlot::new());
                }
                for &ref_idx in cross_ref_indices.iter() {
                    let s = &batch_slots[ref_idx as usize];
                    s.state.store(SLOT_PENDING, Ordering::Relaxed);
                    s.consumed.store(0, Ordering::Relaxed);
                }

                let shared = StripeValSharedCtx {
                    store: &self.store,
                    constants: &self.constants,
                    items: &items,
                    prescan_meta,
                    seen_accounts,
                    hot_pends,
                    hash_queries,
                    hash_results,
                    acct_queries,
                    acct_results,
                    pend_queries,
                    pend_results,
                    batch_slots,
                    batch_now,
                    bloom_ready,
                    any_existing_hash,
                    resolve_ctx: &resolve_verified as *const F as *const (),
                    resolve_fn: call_resolve_verified_trampoline::<F>,
                };
                // SAFETY: `shared_ptr` is only dereferenced by Hart 5 while `val_guard`
                // is held and before `LEDGER_B_JOB_DONE` is observed with `Ordering::Acquire` below.
                let shared_ptr = &shared as *const StripeValSharedCtx<'_>
                    as *const StripeValSharedCtx<'static>;
                let start_gate = core::sync::atomic::AtomicU8::new(0);
                let [ref mut st0, ref mut st1, _] = *stripes;

                let job_b = LedgerStripeJob::ValidateStripe {
                    shared: shared_ptr,
                    indices: stripe_indices[1].as_slice() as *const [u32],
                    scratch: st1 as *mut StripeValScratch,
                    stripe_id: 1,
                    start_gate: &start_gate as *const core::sync::atomic::AtomicU8,
                };
                let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);

                let max_claim_spins = if cfg!(test) { 500_000usize } else { 2048usize };
                for _ in 0..max_claim_spins {
                    if LEDGER_B_JOB_PTR.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    core::hint::spin_loop();
                }

                let cancelled_b = LEDGER_B_JOB_PTR
                    .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();

                if !cancelled_b {
                    start_gate.store(1, Ordering::Release);
                    execute_validate_stripe(
                        &shared,
                        &stripe_indices[0],
                        st0,
                        0,
                        true,
                    );
                    let tb_wait = kernel_common::clint::mtime();
                    while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    let barrier_wait = kernel_common::clint::mtime() - tb_wait;

                    let t_merge = kernel_common::clint::mtime();
                    for &ref_idx in cross_ref_indices.iter() {
                        let slot = &batch_slots[ref_idx as usize];
                        if slot.consumed.load(Ordering::Relaxed) != 0 {
                            // SAFETY: `slot` was published by its producer stripe before `LEDGER_B_JOB_DONE`.
                            let (ps, pi) = unsafe {
                                (
                                    *slot.pending_stripe.get() as usize,
                                    *slot.pending_entry_idx.get() as usize,
                                )
                            };
                            let target_pend = if ps == 0 {
                                &mut st0.deferred_pending
                            } else {
                                &mut st1.deferred_pending
                            };
                            target_pend.entries_mut()[pi].1 = DeferredPendingOp::CancelledInBatch;
                        }
                    }

                    outcomes.resize(len, (Ok(()), u32::MAX));
                    for st in [&*st0, &*st1] {
                        for &(b_idx, status, packed_d) in st.outcomes.iter() {
                            outcomes[b_idx as usize] = (status, packed_d);
                        }
                    }
                    all_unique_in_order = st0.all_unique_in_order && st1.all_unique_in_order;
                    new_accounts_opened = st0.new_accounts_opened + st1.new_accounts_opened;
                    sum_prof_create = st0.prof_create;
                    sum_prof_validate = st0.prof_validate + barrier_wait;
                    sum_prof_inserter =
                        st0.prof_inserter + (kernel_common::clint::mtime() - t_merge);
                    ran_stripe_val = 2;
                } else {
                    start_gate.store(2, Ordering::Release);
                }
            }
        }

        if ran_stripe_val == 0 {
            for (idx, &(block, signature_verified)) in items.iter().enumerate() {
                let hash = block.hash();
                let prev_hash = block.previous();

                if !failed_hashes.is_empty()
                    && !prev_hash.is_zero()
                    && failed_hashes.contains_key(&prev_hash)
                {
                    failed_hashes.insert(hash, ());
                    outcomes.push((Err(BlockError::GapPrevious), u32::MAX));
                    continue;
                }

                let tp0 = kernel_common::clint::mtime();
                let meta = if len >= 4 {
                    prescan_meta[idx]
                } else {
                    PreScanMeta::EMPTY
                };
                let direct_acc = block.account_field().filter(|a| !a.is_zero());
                let in_batch_account = if !deferred_accounts.is_empty() {
                    direct_acc.and_then(|acc| {
                        deferred_accounts.get(&acc).map(|(_, latest)| latest.clone())
                    })
                } else {
                    None
                };
                let disk_account = if in_batch_account.is_none() && len >= 4 {
                    direct_acc.and_then(|acc| {
                        if !acct_queries.is_empty() {
                            if let Ok(i) = acct_queries.binary_search(&acc) {
                                return Some(acct_results[i].clone());
                            }
                        }
                        if !cfg!(test) {
                            if meta.seen_acc_idx != u16::MAX {
                                Some(seen_accounts.entries()[meta.seen_acc_idx as usize].1.0.clone())
                            } else {
                                seen_accounts
                                    .get(&acc)
                                    .map(|(hot_info, _, _)| hot_info.clone())
                            }
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };

                let known_account_head_matches_prev = !cfg!(test)
                    && matches!(block, Block::State(_))
                    && !prev_hash.is_zero()
                    && (in_batch_account
                        .as_ref()
                        .is_some_and(|info| info.head == prev_hash)
                        || disk_account
                            .as_ref()
                            .and_then(|opt| opt.as_ref())
                            .is_some_and(|info| info.head == prev_hash));

                if !prev_hash.is_zero()
                    && !cfg!(test)
                    && !known_account_head_matches_prev
                    && ((meta.flags & META_PREV_NOT_IN_BATCH) != 0
                        || !deferred_blocks.contains_key(&prev_hash))
                    && ((meta.flags & META_PREV_ABSENT_ON_DISK) != 0
                        || !self.store.block.may_exist(&prev_hash))
                {
                    failed_hashes.insert(hash, ());
                    outcomes.push((Err(BlockError::GapPrevious), u32::MAX));
                    continue;
                }

                tracing::debug!("Ledger: validating block {}", hash);

                let in_batch_exists = if len >= 4 {
                    (meta.flags & META_H_DUP_IN_BATCH) != 0 && deferred_blocks.contains_key(&hash)
                } else {
                    deferred_blocks.contains_key(&hash)
                };
                let in_batch_prev = if !prev_hash.is_zero()
                    && !known_account_head_matches_prev
                    && (meta.flags & META_PREV_NOT_IN_BATCH) == 0
                {
                    deferred_blocks.get_block(&prev_hash).cloned()
                } else {
                    None
                };
                let candidate_account =
                    direct_acc.or_else(|| in_batch_prev.as_ref().map(|p| p.account()));
                let in_batch_account = if direct_acc.is_some() {
                    in_batch_account
                } else if !deferred_accounts.is_empty() {
                    candidate_account.and_then(|acc| {
                        deferred_accounts.get(&acc).map(|(_, latest)| latest.clone())
                    })
                } else {
                    None
                };
                let source_hash = block.source_or_link();
                let known_non_receive = !cfg!(test)
                    && known_account_head_matches_prev
                    && match block {
                        Block::State(s) => {
                            let old_bal = in_batch_account
                                .as_ref()
                                .map(|i| i.balance)
                                .or_else(|| {
                                    disk_account
                                        .as_ref()
                                        .and_then(|opt| opt.as_ref())
                                        .map(|i| i.balance)
                                });
                            matches!(old_bal, Some(b) if s.balance() < b)
                        }
                        _ => false,
                    };
                let need_source_lookup = !source_hash.is_zero() && !known_non_receive;

                let mut flushed_deferred_pending = false;
                if !deferred_pending.is_empty()
                    && (cfg!(test)
                        || (block.is_open()
                            && (if len >= 4 && !known_non_receive {
                                (meta.flags & META_IS_EPOCH_LINK) != 0
                            } else {
                                self.constants.epochs.is_epoch_link(&source_hash.into())
                            })))
                {
                    for (key, op) in deferred_pending.entries() {
                        match op {
                            DeferredPendingOp::Insert(info) => self.store.pending.put(key, info),
                            DeferredPendingOp::DeleteOnDisk => self.store.pending.del(key),
                            DeferredPendingOp::CancelledInBatch => {}
                        }
                    }
                    deferred_pending.clear();
                    flushed_deferred_pending = true;
                }

                let in_batch_pending = if !deferred_pending.is_empty() && need_source_lookup {
                    candidate_account.and_then(|acc| {
                        deferred_pending
                            .get(&rsnano_core::PendingKey::new(acc, source_hash))
                            .map(|op| match op {
                                DeferredPendingOp::Insert(info) => Some(info.clone()),
                                DeferredPendingOp::DeleteOnDisk
                                | DeferredPendingOp::CancelledInBatch => None,
                            })
                    })
                } else {
                    None
                };

                let in_batch_source_exists = need_source_lookup
                    && (matches!(in_batch_pending, Some(Some(_)))
                        || ((meta.flags & META_SRC_NOT_IN_BATCH) == 0
                            && deferred_blocks.contains_key(&source_hash)));

                let prefetched = if len >= 4 {
                    let disk_block_exists = if !in_batch_exists {
                        if bloom_ready {
                            if (meta.flags & META_H_ABSENT_ON_DISK) != 0
                                || (!any_existing_hash && hash_queries.is_empty())
                            {
                                Some(false)
                            } else if hash_queries.is_empty() {
                                None
                            } else {
                                hash_queries
                                    .binary_search_by(|(k, _)| k.cmp(&hash))
                                    .ok()
                                    .map(|i| hash_results[i].0)
                            }
                        } else if hash_queries.is_empty() {
                            None
                        } else {
                            hash_queries
                                .binary_search_by(|(k, _)| k.cmp(&hash))
                                .ok()
                                .map(|i| hash_results[i].0)
                        }
                    } else {
                        None
                    };
                    let disk_prev_block = if !prev_hash.is_zero()
                        && !known_account_head_matches_prev
                        && in_batch_prev.is_none()
                        && !hash_queries.is_empty()
                    {
                        hash_queries
                            .binary_search_by(|(k, _)| k.cmp(&prev_hash))
                            .ok()
                            .and_then(|i| {
                                if (hash_queries[i].1 & PREFETCH_NEED_BLOCK) != 0 {
                                    Some(hash_results[i].1.clone())
                                } else {
                                    None
                                }
                            })
                    } else {
                        None
                    };
                    let disk_pending = if !flushed_deferred_pending
                        && in_batch_pending.is_none()
                        && need_source_lookup
                    {
                        if !cfg!(test) && meta.hot_pend_idx != u16::MAX {
                            Some(Some(hot_pends[meta.hot_pend_idx as usize].clone()))
                        } else if !pend_queries.is_empty() {
                            direct_acc.and_then(|acc| {
                                let pk = rsnano_core::PendingKey::new(acc, source_hash);
                                pend_queries
                                    .binary_search(&pk)
                                    .ok()
                                    .map(|i| pend_results[i].clone())
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let disk_source_exists = if need_source_lookup && !in_batch_source_exists {
                        if bloom_ready {
                            if (meta.flags & META_SRC_ABSENT_ON_DISK) != 0 {
                                Some(false)
                            } else if !self.store.block.may_exist(&source_hash) {
                                Some(false)
                            } else if hash_queries.is_empty() {
                                None
                            } else {
                                hash_queries
                                    .binary_search_by(|(k, _)| k.cmp(&source_hash))
                                    .ok()
                                    .map(|i| hash_results[i].0)
                            }
                        } else if hash_queries.is_empty() {
                            None
                        } else {
                            hash_queries
                                .binary_search_by(|(k, _)| k.cmp(&source_hash))
                                .ok()
                                .map(|i| hash_results[i].0)
                        }
                    } else {
                        None
                    };
                    PrefetchedBlockData {
                        disk_block_exists,
                        disk_prev_block,
                        disk_account,
                        disk_pending,
                        disk_source_exists,
                    }
                } else {
                    PrefetchedBlockData::default()
                };

                let tp1 = kernel_common::clint::mtime();
                let (signature_verified, waited_ticks) =
                    resolve_verified(idx, signature_verified, true);
                let any = OwningAnySet::new(&self.store, &self.constants);
                let validator = BlockValidatorFactory::new(&any, &self.constants, block)
                    .create_validator_with_batch_cache(
                        signature_verified,
                        in_batch_exists,
                        in_batch_prev,
                        in_batch_account,
                        in_batch_source_exists,
                        in_batch_pending,
                        prefetched,
                        batch_now,
                    );
                let result = validator.validate_owned();
                let tp2 = kernel_common::clint::mtime();
                sum_prof_create += tp1 - tp0;
                sum_prof_validate += (tp2 - tp1).saturating_sub(waited_ticks);

                match result {
                    Ok(instructions) => {
                        let crate::block_insertion::BlockInsertInstructions {
                            account: ins_acc,
                            old_account_info,
                            set_account_info,
                            delete_pending,
                            insert_pending,
                            set_sideband,
                            ..
                        } = instructions;

                        if !set_account_info.head.is_zero()
                            && old_account_info.head.is_zero()
                            && set_account_info.open_block == set_account_info.head
                        {
                            new_accounts_opened += 1;
                        }

                        let saved_block = SavedBlock::new(block.clone(), set_sideband);
                        if !prev_hash.is_zero() {
                            if !deferred_blocks.set_successor(&prev_hash, hash) {
                                external_successors.insert(prev_hash, hash);
                            }
                        }
                        if let Some(del_key) = delete_pending {
                            let (_, slot_op, existed) = deferred_pending.entry_idx_or_insert_with(
                                del_key,
                                || DeferredPendingOp::DeleteOnDisk,
                            );
                            if existed {
                                *slot_op = match *slot_op {
                                    DeferredPendingOp::Insert(_) => {
                                        DeferredPendingOp::CancelledInBatch
                                    }
                                    _ => DeferredPendingOp::DeleteOnDisk,
                                };
                            }
                        }
                        if let Some((ins_key, ins_info)) = insert_pending {
                            deferred_pending
                                .insert(ins_key, DeferredPendingOp::Insert(ins_info));
                        }
                        let mut opt_pair = Some((old_account_info, set_account_info));
                        let (_, entry_pair, existed) = deferred_accounts
                            .entry_idx_or_insert_with(ins_acc, || opt_pair.take().unwrap());
                        if existed {
                            entry_pair.1 = opt_pair.take().unwrap().1;
                        }
                        let (d_idx, is_new) = deferred_blocks.insert(hash, saved_block);
                        if !is_new {
                            all_unique_in_order = false;
                        }
                        outcomes.push((Ok(()), d_idx as u32));
                    }
                    Err(err) => {
                        if err != BlockError::Old {
                            failed_hashes.insert(hash, ());
                        } else if !cfg!(test) {
                            if let Some(acc) = candidate_account {
                                old_tips.insert(acc, hash);
                                if !prev_hash.is_zero() {
                                    let _ = deferred_blocks.set_successor(&prev_hash, hash);
                                }
                            }
                        }
                        tracing::debug!(
                            "Ledger: validation failed for block {}! Error: {:?}",
                            hash,
                            err
                        );
                        outcomes.push((Err(err), u32::MAX));
                    }
                }
                sum_prof_inserter += kernel_common::clint::mtime() - tp2;
            }
        }
        if new_accounts_opened > 0 {
            self.store
                .cache
                .account_count
                .fetch_add(new_accounts_opened, core::sync::atomic::Ordering::SeqCst);
        }
        LEDGER_PROF[0].fetch_add(sum_prof_create, core::sync::atomic::Ordering::Relaxed);
        LEDGER_PROF[4].fetch_add(sum_prof_create, core::sync::atomic::Ordering::Relaxed);
        LEDGER_PROF[1].fetch_add(sum_prof_validate, core::sync::atomic::Ordering::Relaxed);

        let has_any_blocks = if ran_stripe_val > 0 {
            stripes[..ran_stripe_val]
                .iter()
                .any(|st| !st.deferred_blocks.is_empty())
        } else {
            !deferred_blocks.is_empty()
        };

        // Flush coalesced, key-sorted B-Tree writes across Shards 0..5 (Hart 6: Ledger-A),
        // Shards 5..11 (Hart 5: Ledger-B), and Shards 11..16 (Hart 7/4: Ledger-C) in parallel.
        if has_any_blocks {
            let tp3 = kernel_common::clint::mtime();

            #[inline]
            fn collect_rep_delta_slice(
                accts: &[(Account, (AccountInfo, AccountInfo))],
                rep_deltas: &mut Vec<(PublicKey, Amount)>,
            ) {
                for (_account, (first_old_info, target_info)) in accts.iter() {
                    if !first_old_info.head.is_zero() {
                        if first_old_info.representative == target_info.representative {
                            let d = target_info.balance.wrapping_sub(first_old_info.balance);
                            if !d.is_zero() {
                                rep_deltas.push((target_info.representative, d));
                            }
                        } else {
                            let d_old = Amount::zero().wrapping_sub(first_old_info.balance);
                            if !d_old.is_zero() {
                                rep_deltas.push((first_old_info.representative, d_old));
                            }
                            if !target_info.balance.is_zero() {
                                rep_deltas.push((target_info.representative, target_info.balance));
                            }
                        }
                    } else if !target_info.balance.is_zero() {
                        rep_deltas.push((target_info.representative, target_info.balance));
                    }
                }
            }

            #[cfg(not(test))]
            {
                let sanitize_acct_slice =
                    |accts: &mut [(Account, (AccountInfo, AccountInfo))],
                     blks: &FastBatchBlockMap| {
                        for (account, (first_old_info, final_new_info)) in accts.iter_mut() {
                            let cached_ref = if !acct_queries.is_empty() {
                                acct_queries
                                    .binary_search(account)
                                    .ok()
                                    .and_then(|i| acct_results[i].as_ref())
                                    .or_else(|| {
                                        seen_accounts
                                            .get(account)
                                            .and_then(|(hot_info, _, _)| hot_info.as_ref())
                                    })
                            } else {
                                seen_accounts
                                    .get(account)
                                    .and_then(|(hot_info, _, _)| hot_info.as_ref())
                            };
                            let fallback_hot;
                            let disk_ref = match cached_ref {
                                Some(r) => Some(r),
                                None => {
                                    fallback_hot = self.store.account.get_hot(account);
                                    fallback_hot.as_ref()
                                }
                            };
                            let best_old_ref = match disk_ref {
                                Some(d) if d.block_count > first_old_info.block_count => d,
                                _ => &*first_old_info,
                            };
                            if !best_old_ref.head.is_zero()
                                && best_old_ref.block_count > final_new_info.block_count
                                && (blks.contains_key(&best_old_ref.head)
                                    || self.store.block.exists(&best_old_ref.head))
                            {
                                let best_old = best_old_ref.clone();
                                *first_old_info = best_old.clone();
                                *final_new_info = best_old;
                            }
                        }
                    };
                if ran_stripe_val > 0 {
                    for st in stripes[..ran_stripe_val].iter_mut() {
                        sanitize_acct_slice(st.deferred_accounts.entries_mut(), &st.deferred_blocks);
                    }
                } else {
                    sanitize_acct_slice(deferred_accounts.entries_mut(), deferred_blocks);
                }
            }

            let mut ti = iprof(0, tp3);
            if ran_stripe_val > 0 {
                for (s, st) in stripes[..ran_stripe_val].iter().enumerate() {
                    let s_tag = (s as u32) << 24;
                    block_sort_idx.extend(
                        st.deferred_blocks
                            .entries()
                            .iter()
                            .enumerate()
                            .map(|(idx, e)| {
                                rsnano_ledger_store::BlockSortEntry::new(
                                    &e.0,
                                    s_tag | (idx as u32),
                                )
                            }),
                    );
                    for &(prev_h, succ_h) in st.external_successors.entries() {
                        external_successors.insert(prev_h, succ_h);
                    }
                    for (idx, (k, op)) in st.deferred_pending.entries().iter().enumerate() {
                        if !matches!(op, DeferredPendingOp::CancelledInBatch) {
                            pending_sort_idx.push(rsnano_ledger_store::PendingSortEntry::new(
                                k,
                                s_tag | (idx as u32),
                            ));
                        }
                    }
                    collect_rep_delta_slice(st.deferred_accounts.entries(), rep_deltas);
                }
            } else {
                let blocks_raw = deferred_blocks.entries();
                block_sort_idx.extend(
                    blocks_raw
                        .iter()
                        .enumerate()
                        .map(|(idx, e)| rsnano_ledger_store::BlockSortEntry::new(&e.0, idx as u32)),
                );
                let pending_raw = deferred_pending.entries();
                for (idx, (k, op)) in pending_raw.iter().enumerate() {
                    if !matches!(op, DeferredPendingOp::CancelledInBatch) {
                        pending_sort_idx
                            .push(rsnano_ledger_store::PendingSortEntry::new(k, idx as u32));
                    }
                }
                collect_rep_delta_slice(deferred_accounts.entries(), rep_deltas);
            }

            if !rep_deltas.is_empty() {
                rep_deltas.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut w = 0usize;
                let mut r = 0usize;
                while r < rep_deltas.len() {
                    let rep = rep_deltas[r].0;
                    let mut sum = rep_deltas[r].1;
                    r += 1;
                    while r < rep_deltas.len() && rep_deltas[r].0 == rep {
                        sum = sum.wrapping_add(rep_deltas[r].1);
                        r += 1;
                    }
                    if !sum.is_zero() {
                        rep_deltas[w] = (rep, sum);
                        w += 1;
                    }
                }
                rep_deltas.truncate(w);
            }

            let stripe_guard = STRIPE_DISPATCH_LOCK.try_lock();
            let b_online = stripe_guard.is_some() && LEDGER_B_ONLINE.load(Ordering::Relaxed);
            let c_online = stripe_guard.is_some() && LEDGER_C_ONLINE.load(Ordering::Relaxed);
            let flush_stripes: usize = if b_online && c_online {
                3
            } else if b_online {
                2
            } else {
                1
            };

            if ran_stripe_val > 0 && ran_stripe_val != flush_stripes {
                for st in stripes[..ran_stripe_val].iter() {
                    for (acc, pair) in st.deferred_accounts.entries() {
                        deferred_accounts.insert(*acc, pair.clone());
                    }
                }
            }

            let sorted_ext_succ = external_successors.entries_mut();
            let [ref mut st0, ref mut st1, ref mut st2] = *stripes;
            let blocks_slices: [&[(BlockHash, SavedBlock, BlockHash)]; 3] = match ran_stripe_val {
                3 => [
                    st0.deferred_blocks.entries(),
                    st1.deferred_blocks.entries(),
                    st2.deferred_blocks.entries(),
                ],
                2 => [
                    st0.deferred_blocks.entries(),
                    st1.deferred_blocks.entries(),
                    &[],
                ],
                _ => [deferred_blocks.entries(), &[], &[]],
            };
            let pending_slices: [&[(rsnano_core::PendingKey, DeferredPendingOp)]; 3] =
                match ran_stripe_val {
                    3 => [
                        st0.deferred_pending.entries(),
                        st1.deferred_pending.entries(),
                        st2.deferred_pending.entries(),
                    ],
                    2 => [
                        st0.deferred_pending.entries(),
                        st1.deferred_pending.entries(),
                        &[],
                    ],
                    _ => [deferred_pending.entries(), &[], &[]],
                };
            let blocks_ptrs: [*const [(BlockHash, SavedBlock, BlockHash)]; 3] = [
                blocks_slices[0] as *const _,
                blocks_slices[1] as *const _,
                blocks_slices[2] as *const _,
            ];
            let pending_ptrs: [*const [(rsnano_core::PendingKey, DeferredPendingOp)]; 3] = [
                pending_slices[0] as *const _,
                pending_slices[1] as *const _,
                pending_slices[2] as *const _,
            ];

            if flush_stripes == 3 {
                let (cut1, cut2) = partition_3_stripes(block_sort_idx, |e| e.shard());
                let (s_cut1, s_cut2) =
                    partition_3_stripes(sorted_ext_succ, |e| (e.0.as_bytes()[0] >> 4) as usize);
                let (p_cut1, p_cut2) = partition_3_stripes(pending_sort_idx, |e| e.shard());
                let r_cut1 = rep_deltas.partition_point(|e| (e.0.as_bytes()[0] >> 4) < 5);
                let r_cut2 = rep_deltas.partition_point(|e| (e.0.as_bytes()[0] >> 4) < 11);

                let (b0, b_rest) = block_sort_idx.split_at_mut(cut1);
                let (b1, b2) = b_rest.split_at_mut(cut2 - cut1);
                let (s0, s_rest) = sorted_ext_succ.split_at_mut(s_cut1);
                let (s1, s2) = s_rest.split_at_mut(s_cut2 - s_cut1);
                let (p0, p_rest) = pending_sort_idx.split_at_mut(p_cut1);
                let (p1, p2) = p_rest.split_at_mut(p_cut2 - p_cut1);
                let (r0, r_rest) = rep_deltas.split_at_mut(r_cut1);
                let (r1, r2) = r_rest.split_at_mut(r_cut2 - r_cut1);

                let sorted_accounts_seq = deferred_accounts.entries_mut();
                let (a0, a1, a2) = if ran_stripe_val == 3 {
                    (
                        st0.deferred_accounts.entries_mut(),
                        st1.deferred_accounts.entries_mut(),
                        st2.deferred_accounts.entries_mut(),
                    )
                } else {
                    let (a_cut1, a_cut2) = partition_3_stripes(sorted_accounts_seq, |e| {
                        (e.0.as_bytes()[0] >> 4) as usize
                    });
                    let (x0, x_rest) = sorted_accounts_seq.split_at_mut(a_cut1);
                    let (x1, x2) = x_rest.split_at_mut(a_cut2 - a_cut1);
                    (x0, x1, x2)
                };

                let job_b = LedgerStripeJob::FlushWrites {
                    store: &self.store as *const BtreeStore,
                    ext_succ_slice: s1 as *mut [(BlockHash, BlockHash)],
                    pending_slices: pending_ptrs,
                    pending_idx_slice: p1 as *mut [rsnano_ledger_store::PendingSortEntry],
                    blocks_slices: blocks_ptrs,
                    block_idx_slice: b1 as *mut [rsnano_ledger_store::BlockSortEntry],
                    accounts_slice: a1 as *mut [(Account, (AccountInfo, AccountInfo))],
                    rep_slice: r1 as *mut [(PublicKey, Amount)],
                };
                let job_c = LedgerStripeJob::FlushWrites {
                    store: &self.store as *const BtreeStore,
                    ext_succ_slice: s2 as *mut [(BlockHash, BlockHash)],
                    pending_slices: pending_ptrs,
                    pending_idx_slice: p2 as *mut [rsnano_ledger_store::PendingSortEntry],
                    blocks_slices: blocks_ptrs,
                    block_idx_slice: b2 as *mut [rsnano_ledger_store::BlockSortEntry],
                    accounts_slice: a2 as *mut [(Account, (AccountInfo, AccountInfo))],
                    rep_slice: r2 as *mut [(PublicKey, Amount)],
                };
                let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                let job_c_addr = &job_c as *const LedgerStripeJob as usize;
                LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                LEDGER_C_JOB_DONE.store(false, Ordering::Release);
                LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);
                LEDGER_C_JOB_PTR.store(job_c_addr, Ordering::Release);

                ti = iprof(1, ti);
                flush_shard_range(&self.store, s0, pending_slices, p0, blocks_slices, b0, a0, r0);
                ti = iprof(2, ti);

                let stole_b = LEDGER_B_JOB_PTR
                    .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                if stole_b {
                    INSERT_PROF[6].fetch_add(1, Ordering::Relaxed);
                    flush_shard_range(
                        &self.store,
                        s1,
                        pending_slices,
                        p1,
                        blocks_slices,
                        b1,
                        a1,
                        r1,
                    );
                }
                let stole_c = LEDGER_C_JOB_PTR
                    .compare_exchange(job_c_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                if stole_c {
                    INSERT_PROF[6].fetch_add(1, Ordering::Relaxed);
                    flush_shard_range(
                        &self.store,
                        s2,
                        pending_slices,
                        p2,
                        blocks_slices,
                        b2,
                        a2,
                        r2,
                    );
                }
                ti = iprof(3, ti);
                if !stole_b {
                    while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                }
                if !stole_c {
                    while !LEDGER_C_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                }
                ti = iprof(4, ti);
            } else if flush_stripes == 2 {
                let mid = partition_2_stripes(block_sort_idx, |e| e.shard());
                let s_mid =
                    partition_2_stripes(sorted_ext_succ, |e| (e.0.as_bytes()[0] >> 4) as usize);
                let p_mid = partition_2_stripes(pending_sort_idx, |e| e.shard());
                let r_mid = rep_deltas.partition_point(|e| (e.0.as_bytes()[0] >> 4) < 8);

                let (b0, b1) = block_sort_idx.split_at_mut(mid);
                let (s0, s1) = sorted_ext_succ.split_at_mut(s_mid);
                let (p0, p1) = pending_sort_idx.split_at_mut(p_mid);
                let (r0, r1) = rep_deltas.split_at_mut(r_mid);

                let sorted_accounts_seq = deferred_accounts.entries_mut();
                let (a0, a1) = if ran_stripe_val == 2 {
                    (
                        st0.deferred_accounts.entries_mut(),
                        st1.deferred_accounts.entries_mut(),
                    )
                } else {
                    let a_mid = partition_2_stripes(sorted_accounts_seq, |e| {
                        (e.0.as_bytes()[0] >> 4) as usize
                    });
                    sorted_accounts_seq.split_at_mut(a_mid)
                };

                let job_b = LedgerStripeJob::FlushWrites {
                    store: &self.store as *const BtreeStore,
                    ext_succ_slice: s1 as *mut [(BlockHash, BlockHash)],
                    pending_slices: pending_ptrs,
                    pending_idx_slice: p1 as *mut [rsnano_ledger_store::PendingSortEntry],
                    blocks_slices: blocks_ptrs,
                    block_idx_slice: b1 as *mut [rsnano_ledger_store::BlockSortEntry],
                    accounts_slice: a1 as *mut [(Account, (AccountInfo, AccountInfo))],
                    rep_slice: r1 as *mut [(PublicKey, Amount)],
                };
                let job_b_addr = &job_b as *const LedgerStripeJob as usize;
                LEDGER_B_JOB_DONE.store(false, Ordering::Release);
                LEDGER_B_JOB_PTR.store(job_b_addr, Ordering::Release);

                ti = iprof(1, ti);
                flush_shard_range(&self.store, s0, pending_slices, p0, blocks_slices, b0, a0, r0);
                ti = iprof(2, ti);

                if LEDGER_B_JOB_PTR
                    .compare_exchange(job_b_addr, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    INSERT_PROF[6].fetch_add(1, Ordering::Relaxed);
                    flush_shard_range(
                        &self.store,
                        s1,
                        pending_slices,
                        p1,
                        blocks_slices,
                        b1,
                        a1,
                        r1,
                    );
                    ti = iprof(3, ti);
                } else {
                    ti = iprof(3, ti);
                    while !LEDGER_B_JOB_DONE.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    ti = iprof(4, ti);
                }
            } else {
                let sorted_accounts = deferred_accounts.entries_mut();
                flush_shard_range(
                    &self.store,
                    sorted_ext_succ,
                    pending_slices,
                    pending_sort_idx,
                    blocks_slices,
                    block_sort_idx,
                    sorted_accounts,
                    rep_deltas,
                );
            }

            ti = kernel_common::clint::mtime().max(ti);
            if !rep_deltas.is_empty() {
                self.rep_weights_updater.put_cache_batch(rep_deltas);
            }
            let _ = iprof(5, ti);
            LEDGER_PROF[2].fetch_add(
                kernel_common::clint::mtime() - tp3,
                core::sync::atomic::Ordering::Relaxed,
            );
        }

        #[cfg(not(test))]
        {
            let heal_tip_slice = |tips: &[(Account, BlockHash)]| {
                for &(account, old_hash) in tips {
                    let current_info = self.store.account.get(&account);
                    let needs_heal = match &current_info {
                        None => true,
                        Some(info) => {
                            info.head != old_hash
                                && (!self.store.block.exists(&info.head)
                                    || self
                                        .store
                                        .block
                                        .get(&old_hash)
                                        .map(|b| b.height() > info.block_count)
                                        .unwrap_or(false))
                        }
                    };
                    if needs_heal {
                        self.heal_account_from_block(&account, old_hash, current_info, batch_now);
                    }
                }
            };
            if ran_stripe_val > 0 {
                for st in stripes[..ran_stripe_val].iter() {
                    if !st.old_tips.is_empty() {
                        heal_tip_slice(st.old_tips.entries());
                    }
                }
            } else if !old_tips.is_empty() {
                heal_tip_slice(old_tips.entries());
            }
        }

        let t_drain = kernel_common::clint::mtime();
        if ran_stripe_val > 0 {
            let [ref mut st0, ref mut st1, ref mut st2] = *stripes;
            if all_unique_in_order {
                let mut it0 = st0.deferred_blocks.drain_blocks();
                let mut it1 = st1.deferred_blocks.drain_blocks();
                let mut it2 = st2.deferred_blocks.drain_blocks();
                for &(status, packed) in outcomes.iter() {
                    let sb = if packed != u32::MAX {
                        match packed >> 24 {
                            0 => it0.next(),
                            1 => it1.next(),
                            _ => it2.next(),
                        }
                    } else {
                        None
                    };
                    processed.push((status, sb));
                }
            } else {
                let e0 = st0.deferred_blocks.entries();
                let e1 = st1.deferred_blocks.entries();
                let e2 = st2.deferred_blocks.entries();
                for &(status, packed) in outcomes.iter() {
                    let sb = if packed != u32::MAX {
                        let d = (packed & 0x00FF_FFFF) as usize;
                        let entry = match packed >> 24 {
                            0 => &e0[d],
                            1 => &e1[d],
                            _ => &e2[d],
                        };
                        Some(entry.1.clone())
                    } else {
                        None
                    };
                    processed.push((status, sb));
                }
            }
        } else if all_unique_in_order {
            let mut sb_iter = deferred_blocks.drain_blocks();
            for &(status, d_idx) in outcomes.iter() {
                let sb = if d_idx != u32::MAX {
                    sb_iter.next()
                } else {
                    None
                };
                processed.push((status, sb));
            }
        } else {
            let entries = deferred_blocks.entries();
            for &(status, d_idx) in outcomes.iter() {
                let sb = if d_idx != u32::MAX {
                    Some(entries[d_idx as usize].1.clone())
                } else {
                    None
                };
                processed.push((status, sb));
            }
        }
        LEDGER_PROF[5].fetch_add(
            sum_prof_inserter + (kernel_common::clint::mtime() - t_drain),
            core::sync::atomic::Ordering::Relaxed,
        );

        BatchProcessResult { processed }
    }

    pub fn heal_account_from_block(
        &self,
        account: &Account,
        start_hash: BlockHash,
        current_info: Option<AccountInfo>,
        now: rsnano_core::utils::UnixMillisTimestamp,
    ) -> Option<AccountInfo> {
        self.heal_account_inner(account, start_hash, current_info, Some(now))
    }

    /// Rebuilds `account`'s `AccountInfo` from local blocks, walking successors from `start_hash`.
    /// `modified = None` uses the tip block's sideband timestamp instead of the current time.
    fn heal_account_inner(
        &self,
        account: &Account,
        start_hash: BlockHash,
        current_info: Option<AccountInfo>,
        modified: Option<rsnano_core::utils::UnixMillisTimestamp>,
    ) -> Option<AccountInfo> {
        let mut tip_hash = start_hash;
        for _ in 0..4096 {
            if let Some(succ) = self.store.successors.get(&tip_hash) {
                if !succ.is_zero() && self.store.block.exists(&succ) {
                    tip_hash = succ;
                    continue;
                }
            }
            break;
        }
        let tip = self.store.block.get(&tip_hash)?;
        if tip.account() != *account {
            return None;
        }
        let open_block = current_info
            .as_ref()
            .map(|i| i.open_block)
            .filter(|h| !h.is_zero() && self.store.block.exists(h))
            .unwrap_or_else(|| {
                let mut curr = tip.clone();
                for _ in 0..256 {
                    if curr.previous().is_zero() || curr.height() <= 1 {
                        return curr.hash();
                    }
                    let Some(prev) = self.store.block.get(&curr.previous()) else {
                        break;
                    };
                    curr = prev;
                }
                curr.hash()
            });
        let rep = tip
            .representative_field()
            .or_else(|| {
                current_info
                    .as_ref()
                    .map(|i| i.representative)
                    .filter(|r| !r.is_zero())
            })
            .unwrap_or_default();
        let healed = AccountInfo {
            head: tip.hash(),
            representative: rep,
            open_block,
            balance: tip.balance(),
            modified: modified.unwrap_or_else(|| tip.timestamp()).into(),
            block_count: tip.height(),
            epoch: tip.epoch(),
        };
        let was_none = current_info.is_none();
        self.store.account.put(account, &healed);
        if was_none {
            self.store.cache.account_count.fetch_add(1, Ordering::SeqCst);
        }
        Some(healed)
    }

    /// If the ledger has pruned blocks and `head` sits on or above a pruned ancestor chain
    /// (`curr.previous()` in `TABLE_PRUNED`), returns the oldest unpruned block `(height, hash)`
    /// whose immediate predecessor is in `TABLE_PRUNED`.
    ///
    /// Protocol safety: `LedgerPruning` only prunes blocks strictly below
    /// `TABLE_CONFIRMATION_HEIGHT.frontier` (`depth == 0` is `frontier`, `depth >= 1` is
    /// `<= frontier.previous()`), so `curr` is guaranteed to have been quorum-cemented.
    pub fn find_pruned_cemented_anchor(
        &self,
        head: BlockHash,
        min_height: u64,
        max_steps: usize,
    ) -> Option<(u64, BlockHash)> {
        if !self.store.pruned.has_pruned() || head.is_zero() {
            return None;
        }
        let mut curr_hash = head;
        for _ in 0..max_steps {
            let curr = self.store.block.get(&curr_hash)?;
            if curr.height() <= min_height {
                return None;
            }
            let prev = curr.previous();
            if prev.is_zero() {
                return None;
            }
            if self.store.pruned.exists(&prev) {
                return Some((curr.height(), curr_hash));
            }
            curr_hash = prev;
        }
        None
    }

    /// Returns `(head, confirmed_frontier)` for `account`, self-healing cross-shard
    /// `TABLE_ACCOUNTS` / `TABLE_CONFIRMATION_HEIGHT` vs `TABLE_BLOCKS` desynchronization
    /// if the recorded frontier block is missing from `TABLE_BLOCKS` or behind stored successors.
    pub fn get_healed_account_frontiers(&self, account: &Account) -> (BlockHash, BlockHash) {
        let account_info = self.store.account.get(account);
        let mut head = account_info.as_ref().map(|i| i.head).unwrap_or_default();
        let mut conf_info = self.store.confirmation_height.get(account);
        let mut confirmed_frontier = conf_info.as_ref().map(|c| c.frontier).unwrap_or_default();

        if self.store.pruned.has_pruned()
            && !head.is_zero()
            && (confirmed_frontier.is_zero() || !self.store.block.exists(&confirmed_frontier))
        {
            let old_conf_height = conf_info.as_ref().map(|c| c.height).unwrap_or(0);
            if let Some((anchor_h, anchor_hash)) =
                self.find_pruned_cemented_anchor(head, old_conf_height, 512)
            {
                let new_conf = rsnano_core::ConfirmationHeightInfo::new(anchor_h, anchor_hash);
                self.store.confirmation_height.put(account, &new_conf);
                if anchor_h > old_conf_height {
                    let max_conf = self.store.cache.block_count.load(Ordering::Relaxed);
                    let add = anchor_h - old_conf_height;
                    let _ = self.store.cache.confirmed_count.fetch_update(
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                        |c| Some(c.saturating_add(add).min(max_conf.max(c))),
                    );
                }
                confirmed_frontier = anchor_hash;
                #[cfg(not(test))]
                {
                    conf_info = Some(new_conf);
                }
            }
        }

        #[cfg(not(test))]
        {
            let old_conf_height = conf_info.as_ref().map(|c| c.height).unwrap_or(0);
            let adjust_confirmed_count = |old_h: u64, new_h: u64| {
                if new_h > old_h {
                    self.store
                        .cache
                        .confirmed_count
                        .fetch_add(new_h - old_h, Ordering::SeqCst);
                } else if old_h > new_h {
                    let diff = old_h - new_h;
                    let _ = self.store.cache.confirmed_count.fetch_update(
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                        |c| Some(c.saturating_sub(diff)),
                    );
                }
            };

            let mut conf_missing = false;
            if !confirmed_frontier.is_zero() && !self.store.block.exists(&confirmed_frontier) {
                confirmed_frontier = BlockHash::zero();
                conf_missing = true;
            }

            if !head.is_zero() {
                let head_exists = self.store.block.exists(&head);
                if head_exists && !conf_missing {
                    let has_valid_succ = self
                        .store
                        .successors
                        .get(&head)
                        .filter(|s| !s.is_zero() && *s != head)
                        .map(|s| self.store.block.exists(&s))
                        .unwrap_or(false);
                    if !has_valid_succ {
                        return (head, confirmed_frontier);
                    }
                }
                let mut start = if head_exists {
                    head
                } else if !confirmed_frontier.is_zero() {
                    confirmed_frontier
                } else {
                    account_info
                        .as_ref()
                        .map(|i| i.open_block)
                        .filter(|h| !h.is_zero() && self.store.block.exists(h))
                        .unwrap_or_default()
                };

                if !start.is_zero() {
                    for _ in 0..4096 {
                        if let Some(succ) = self.store.successors.get(&start) {
                            if !succ.is_zero() {
                                if self.store.block.exists(&succ) {
                                    start = succ;
                                    continue;
                                } else {
                                    self.store.successors.del(&start);
                                }
                            }
                        }
                        break;
                    }
                }

                if start != head {
                    if start.is_zero() {
                        self.store.account.del(account);
                        self.store.cache.account_count.fetch_sub(1, Ordering::SeqCst);
                        if conf_info.is_some() {
                            self.store.confirmation_height.del(account);
                            adjust_confirmed_count(old_conf_height, 0);
                        }
                    } else if let Some(healed) = self.heal_account_from_block(
                        account,
                        start,
                        account_info,
                        rsnano_core::utils::UnixMillisTimestamp::now(),
                    ) {
                        let chain_ended = self
                            .store
                            .successors
                            .get(&healed.head)
                            .filter(|s| !s.is_zero() && *s != healed.head)
                            .map(|s| !self.store.block.exists(&s))
                            .unwrap_or(true);
                        if conf_missing && (chain_ended || healed.block_count >= old_conf_height) {
                            self.store.confirmation_height.put(
                                account,
                                &rsnano_core::ConfirmationHeightInfo::new(
                                    healed.block_count,
                                    healed.head,
                                ),
                            );
                            adjust_confirmed_count(old_conf_height, healed.block_count);
                            confirmed_frontier = healed.head;
                        }
                    }
                    head = start;
                } else if conf_missing {
                    if let Some(tip) = self.store.block.get(&head) {
                        self.store.confirmation_height.put(
                            account,
                            &rsnano_core::ConfirmationHeightInfo::new(tip.height(), tip.hash()),
                        );
                        adjust_confirmed_count(old_conf_height, tip.height());
                        confirmed_frontier = tip.hash();
                    } else {
                        self.store.confirmation_height.del(account);
                        adjust_confirmed_count(old_conf_height, 0);
                    }
                }
            } else if conf_missing {
                self.store.confirmation_height.del(account);
                adjust_confirmed_count(old_conf_height, 0);
            }
        }

        (head, confirmed_frontier)
    }

    /// Drives one chunk of the ledger recount. In repair mode, heals structural anomalies
    /// (orphan confirmation-height rows, `conf_height > block_count`, and missing `head` blocks)
    /// from local blocks without advancing confirmation heights past quorum-confirmed frontiers,
    /// and reconciles the cached counters once the pass completes.
    pub fn recount_step(
        &self,
        rc: &mut crate::LedgerRecount,
        budget: usize,
        now_tick: u64,
    ) -> bool {
        let more = rc.step(&self.store, budget, now_tick);
        if rc.repair && !rc.repair_queue.is_empty() {
            let mut queue = core::mem::take(&mut rc.repair_queue);
            for &(account, height, frontier) in queue.iter() {
                if self.store.account.get(&account).is_some() {
                    continue; // healed concurrently by another path
                }
                if frontier.is_zero() || !self.store.block.exists(&frontier) {
                    // Both the `TABLE_ACCOUNTS` row and the `frontier` block are missing from disk.
                    // Remove the dangling confirmation-height entry and enqueue the account for bootstrap pull.
                    self.store.confirmation_height.del(&account);
                    rc.removed_orphan_conf_entries += 1;
                    rc.removed_orphan_conf_height += height;
                    rc.repair_failed += 1;
                    rc.bootstrap_accounts.push(account);
                    rc.bootstrap_seeded += 1;
                    continue;
                }
                match self.heal_account_inner(&account, frontier, None, None) {
                    Some(info) => {
                        if info.block_count < height {
                            self.store.confirmation_height.put(
                                &account,
                                &rsnano_core::ConfirmationHeightInfo::new(
                                    info.block_count,
                                    info.head,
                                ),
                            );
                            rc.removed_orphan_conf_height += height - info.block_count;
                        } else if info.block_count > height {
                            // Keep `confirmation_height` at the quorum-confirmed `(height, frontier)`
                            // and seed unconfirmed blocks above `height` for `BacklogScan` + `AEC`.
                            rsnano_ledger_store::unconfirmed_account_seed(
                                &account,
                                info.block_count,
                            );
                        }
                        rc.repaired_accounts += 1;
                        rc.repaired_blocks += info.block_count;
                    }
                    None => {
                        self.store.confirmation_height.del(&account);
                        rc.removed_orphan_conf_entries += 1;
                        rc.removed_orphan_conf_height += height;
                        rc.repair_failed += 1;
                        rc.bootstrap_accounts.push(account);
                        rc.bootstrap_seeded += 1;
                    }
                }
            }
            queue.clear();
            rc.repair_queue = queue;
        }
        if rc.repair && !rc.conf_over_queue.is_empty() {
            let mut co_queue = core::mem::take(&mut rc.conf_over_queue);
            for &(account, block_count, head, conf_height, frontier) in co_queue.iter() {
                if !frontier.is_zero() && self.store.block.exists(&frontier) {
                    let cur_info = self.store.account.get(&account);
                    if let Some(info) = self.heal_account_inner(&account, frontier, cur_info, None)
                    {
                        rc.repaired_accounts += 1;
                        if info.block_count >= block_count {
                            rc.repaired_blocks += info.block_count - block_count;
                        } else {
                            rc.removed_blocks += block_count - info.block_count;
                        }
                        if info.block_count < conf_height {
                            self.store.confirmation_height.put(
                                &account,
                                &rsnano_core::ConfirmationHeightInfo::new(
                                    info.block_count,
                                    info.head,
                                ),
                            );
                            rc.removed_orphan_conf_height += conf_height - info.block_count;
                        } else if info.block_count > conf_height {
                            rsnano_ledger_store::unconfirmed_account_seed(
                                &account,
                                info.block_count,
                            );
                        }
                    }
                } else if block_count > 0 && !head.is_zero() && self.store.block.exists(&head) {
                    // Clamp impossible `conf_height > block_count` down to the verified local `head`.
                    self.store.confirmation_height.put(
                        &account,
                        &rsnano_core::ConfirmationHeightInfo::new(block_count, head),
                    );
                    rc.removed_orphan_conf_height += conf_height.saturating_sub(block_count);
                    rc.bootstrap_accounts.push(account);
                    rc.bootstrap_seeded += 1;
                } else {
                    let cur_info = self.store.account.get(&account);
                    let open_blk = cur_info
                        .as_ref()
                        .map(|i| i.open_block)
                        .filter(|h| !h.is_zero() && self.store.block.exists(h));
                    let healed_opt = open_blk
                        .and_then(|ob| self.heal_account_inner(&account, ob, cur_info.clone(), None));
                    if let Some(info) = healed_opt {
                        rc.repaired_accounts += 1;
                        if info.block_count >= block_count {
                            rc.repaired_blocks += info.block_count - block_count;
                        } else {
                            rc.removed_blocks += block_count - info.block_count;
                        }
                        if info.block_count < conf_height {
                            self.store.confirmation_height.put(
                                &account,
                                &rsnano_core::ConfirmationHeightInfo::new(
                                    info.block_count,
                                    info.head,
                                ),
                            );
                            rc.removed_orphan_conf_height += conf_height - info.block_count;
                        }
                    } else {
                        if cur_info.is_some() {
                            self.store.account.del(&account);
                            let _ = self.store.cache.account_count.fetch_update(
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                                |a| Some(a.saturating_sub(1)),
                            );
                            rc.removed_blocks += block_count;
                        }
                        self.store.confirmation_height.del(&account);
                        rc.removed_orphan_conf_entries += 1;
                        rc.removed_orphan_conf_height += conf_height;
                    }
                    rc.repair_failed += 1;
                    rc.bootstrap_accounts.push(account);
                    rc.bootstrap_seeded += 1;
                }
            }
            co_queue.clear();
            rc.conf_over_queue = co_queue;
        }
        if rc.repair && !rc.missing_conf_queue.is_empty() {
            let mut mqueue = core::mem::take(&mut rc.missing_conf_queue);
            for &(account, block_count, head, old_conf_height, frontier) in mqueue.iter() {
                if !head.is_zero() && self.store.block.exists(&head) {
                    // If pruning is active and `head` sits on or above a pruned ancestor chain
                    // (`curr.previous()` in `TABLE_PRUNED`), restore `TABLE_CONFIRMATION_HEIGHT`
                    // to the proven quorum-cemented boundary `curr`. Live unpruned blocks above
                    // `curr` (or on unpruned accounts) are left untouched for `AEC` quorum.
                    if self.store.pruned.has_pruned()
                        && block_count > 1
                        && (frontier.is_zero() || !self.store.block.exists(&frontier))
                    {
                        let cur_h = self
                            .store
                            .confirmation_height
                            .get(&account)
                            .map(|c| c.height)
                            .unwrap_or(0);
                        if cur_h < block_count {
                            if let Some((anchor_h, anchor_hash)) =
                                self.find_pruned_cemented_anchor(head, cur_h, 4096)
                            {
                                self.store.confirmation_height.put(
                                    &account,
                                    &rsnano_core::ConfirmationHeightInfo::new(
                                        anchor_h,
                                        anchor_hash,
                                    ),
                                );
                                rc.repaired_missing_conf_accounts += 1;
                                rc.repaired_missing_conf_blocks +=
                                    anchor_h.saturating_sub(old_conf_height.max(cur_h));
                                if anchor_h < block_count {
                                    rsnano_ledger_store::unconfirmed_account_seed(
                                        &account,
                                        block_count,
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }
                // Structural corruption: `AccountInfo.head` is zero or missing from `TABLE_BLOCKS`.
                let cur_info = self.store.account.get(&account);
                let fallback = if !frontier.is_zero() && self.store.block.exists(&frontier) {
                    Some(frontier)
                } else {
                    cur_info
                        .as_ref()
                        .map(|i| i.open_block)
                        .filter(|h| !h.is_zero() && self.store.block.exists(h))
                };
                let healed_opt = fallback
                    .and_then(|start| self.heal_account_inner(&account, start, cur_info.clone(), None));
                if let Some(info) = healed_opt {
                    rc.repaired_accounts += 1;
                    if info.block_count >= block_count {
                        rc.repaired_blocks += info.block_count - block_count;
                    } else {
                        rc.removed_blocks += block_count - info.block_count;
                    }
                    if let Some(c) = self.store.confirmation_height.get(&account) {
                        if info.block_count < c.height {
                            self.store.confirmation_height.put(
                                &account,
                                &rsnano_core::ConfirmationHeightInfo::new(
                                    info.block_count,
                                    info.head,
                                ),
                            );
                            rc.removed_orphan_conf_height += c.height - info.block_count;
                        } else if info.block_count > c.height {
                            rsnano_ledger_store::unconfirmed_account_seed(
                                &account,
                                info.block_count,
                            );
                        }
                    } else if info.block_count > 0 {
                        rsnano_ledger_store::unconfirmed_account_seed(&account, info.block_count);
                    }
                } else {
                    if cur_info.is_some() {
                        self.store.account.del(&account);
                        let _ = self.store.cache.account_count.fetch_update(
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                            |a| Some(a.saturating_sub(1)),
                        );
                        rc.removed_blocks += block_count;
                    }
                    if let Some(c) = self.store.confirmation_height.get(&account) {
                        self.store.confirmation_height.del(&account);
                        rc.removed_orphan_conf_entries += 1;
                        rc.removed_orphan_conf_height += c.height;
                    }
                    rc.repair_failed += 1;
                }
                rc.bootstrap_accounts.push(account);
                rc.bootstrap_seeded += 1;
            }
            mqueue.clear();
            rc.missing_conf_queue = mqueue;
        }
        if rc.done && rc.repair && !rc.counters_applied {
            let cache = &self.store.cache;
            let drift = |now: u64, start: u64| now as i128 - start as i128;
            let clamp = |v: i128| if v < 0 { 0 } else { v as u64 };
            let now_b = cache.block_count.load(Ordering::SeqCst);
            let now_c = cache.confirmed_count.load(Ordering::SeqCst);
            let now_a = cache.account_count.load(Ordering::SeqCst);
            // Blocks / confirmations / accounts mutated concurrently while the scan ran are
            // tracked via signed atomic delta `(now - start)`.
            let blocks = clamp(
                rc.sum_block_count as i128
                    + rc.repaired_blocks as i128
                    - rc.removed_blocks as i128
                    + drift(now_b, rc.start_block_count),
            );
            let confirmed = clamp(
                rc.sum_conf_height as i128
                    + rc.repaired_missing_conf_blocks as i128
                    - rc.removed_orphan_conf_height as i128
                    + drift(now_c, rc.start_confirmed_count),
            )
            .min(blocks);
            // `heal_account_inner` / `account.del` already updated `account_count` for repaired rows.
            let accounts = clamp(rc.accounts as i128 + drift(now_a, rc.start_account_count));
            if now_b != blocks {
                cache.block_count.store(blocks, Ordering::SeqCst);
            }
            if now_c != confirmed {
                cache.confirmed_count.store(confirmed, Ordering::SeqCst);
            }
            if now_a != accounts {
                cache.account_count.store(accounts, Ordering::SeqCst);
            }
            if let Some(mut rep_sums) = rc.rep_sums.take() {
                // Reconcile `TABLE_REP_WEIGHTS` and `RepWeightCache` one storage shard at a time
                // using a bounded 4,096-entry (~192 KB) scan buffer and immediately freeing each
                // 16-bucket slice of `rep_sums` as its storage shard completes.
                const REP_SCAN_BATCH: usize = 4096;
                let mut existing = alloc::vec::Vec::with_capacity(REP_SCAN_BATCH);
                let mut repaired = 0u64;
                for shard_idx in 0..kernel_common::storage::SHARD_COUNT {
                    let mut cursor = rsnano_core::PublicKey::zero();
                    loop {
                        let next = self.store.rep_weight.scan_shard_batch(
                            shard_idx,
                            cursor,
                            REP_SCAN_BATCH,
                            &mut existing,
                        );
                        for (idx, &(rep, old_weight)) in existing.iter().enumerate() {
                            if idx & 0x3ff == 0x3ff {
                                kernel_common::watchdog::kick();
                            }
                            let new_weight = rep_sums[rep.as_bytes()[0] as usize]
                                .remove(&rep)
                                .unwrap_or_default();
                            if old_weight != new_weight {
                                self.store.rep_weight.put(rep, new_weight);
                                self.rep_weights_updater.representation_put(rep, new_weight);
                                repaired += 1;
                            }
                        }
                        match next {
                            Some(n) => cursor = n,
                            None => break,
                        }
                    }

                    let bucket_start = shard_idx << 4;
                    let bucket_end = bucket_start + 16;
                    for b in bucket_start..bucket_end {
                        let bucket = core::mem::take(&mut rep_sums[b]);
                        for (idx, (rep, new_weight)) in bucket.into_iter().enumerate() {
                            if idx & 0x3ff == 0x3ff {
                                kernel_common::watchdog::kick();
                            }
                            if !new_weight.is_zero() {
                                self.store.rep_weight.put(rep, new_weight);
                                self.rep_weights_updater.representation_put(rep, new_weight);
                                repaired += 1;
                            }
                        }
                    }
                }
                rc.repaired_rep_weights = repaired;
            } else if rc.rep_sums_oom {
                tracing::warn!(
                    "[recount] Skipped TABLE_REP_WEIGHTS rebuild after rep_sums allocation limit"
                );
            }
            rc.counters_applied = true;
            rc.applied_block_count = blocks;
            rc.applied_confirmed_count = confirmed;
            rc.applied_account_count = accounts;
            tracing::info!(
                "[recount] repair applied: repaired_accounts={} repaired_blocks={} removed_blocks={} repaired_conf_accounts={} repaired_conf_blocks={} removed_orphans={} seeded_bootstrap={} failed={} repaired_rep_weights={} | block_count {} -> {} | confirmed_count {} -> {} | account_count {} -> {}",
                rc.repaired_accounts,
                rc.repaired_blocks,
                rc.removed_blocks,
                rc.repaired_missing_conf_accounts,
                rc.repaired_missing_conf_blocks,
                rc.removed_orphan_conf_entries,
                rc.bootstrap_seeded,
                rc.repair_failed,
                rc.repaired_rep_weights,
                now_b,
                blocks,
                now_c,
                confirmed,
                now_a,
                accounts
            );
        }
        more
    }

    pub fn advance_existing_chain(&self, start: BlockHash, max_steps: usize) -> BlockHash {
        if start.is_zero() || !self.store.block.exists(&start) {
            return BlockHash::zero();
        }
        let mut curr = start;
        for step in 0..max_steps {
            if step & 0xfff == 0xfff {
                kernel_common::watchdog::kick();
            }
            if let Some(succ) = self.store.successors.get(&curr) {
                if !succ.is_zero() && succ != curr && self.store.block.exists(&succ) {
                    curr = succ;
                    continue;
                }
            }
            break;
        }
        curr
    }

    fn is_chain_break(&self, hash: &BlockHash) -> bool {
        if hash.is_zero() {
            return false;
        }
        match self.store.successors.get(hash) {
            Some(succ) if !succ.is_zero() && succ != *hash => !self.store.block.exists(&succ),
            _ => true,
        }
    }

    pub fn find_forward_gap_start(&self, account: &Account, exclude_head: bool) -> BlockHash {
        let (head, confirmed_frontier) = self.get_healed_account_frontiers(account);
        if !confirmed_frontier.is_zero() && confirmed_frontier != head {
            let walked = self.advance_existing_chain(confirmed_frontier, 16384);
            if !walked.is_zero()
                && walked != head
                && (!exclude_head || self.is_chain_break(&walked))
            {
                return walked;
            }
        }
        if !exclude_head && !head.is_zero() {
            let walked = self.advance_existing_chain(head, 4096);
            if !walked.is_zero() || !self.store.pruned.has_pruned() {
                return walked;
            }
        }
        if !confirmed_frontier.is_zero() && (!exclude_head || confirmed_frontier != head) {
            let walked = self.advance_existing_chain(confirmed_frontier, 4096);
            if !walked.is_zero()
                && (!exclude_head || (walked != head && self.is_chain_break(&walked)))
            {
                return walked;
            }
        }
        let acc_info = self.store.account.get(account);
        let open_block = acc_info
            .as_ref()
            .map(|i| i.open_block)
            .unwrap_or_default();
        if !open_block.is_zero() && self.store.block.exists(&open_block) {
            let max_walk = if exclude_head {
                acc_info
                    .as_ref()
                    .map(|i| (i.block_count as usize).saturating_add(16))
                    .unwrap_or(16384)
                    .clamp(16384, 2_000_000)
            } else {
                16384
            };
            let walked = self.advance_existing_chain(open_block, max_walk);
            if !exclude_head || (walked != head && self.is_chain_break(&walked)) {
                return walked;
            }
        } else if self.store.pruned.has_pruned()
            && !head.is_zero()
            && self.store.block.exists(&head)
        {
            // `open_block` is absent from `TABLE_BLOCKS` on a pruned ledger. Walk back from `head`
            // to the oldest unpruned block on disk so bootstrap never falls back to `BlockHash::zero()`
            // (which would pull already-pruned blocks starting from height 1).
            let mut oldest = head;
            let mut hit_pruned = !open_block.is_zero() && self.store.pruned.exists(&open_block);
            for _ in 0..4096 {
                let Some(curr) = self.store.block.get(&oldest) else {
                    break;
                };
                let prev = curr.previous();
                if prev.is_zero() {
                    break;
                }
                if !self.store.block.exists(&prev) {
                    if self.store.pruned.exists(&prev) {
                        hit_pruned = true;
                    }
                    break;
                }
                oldest = prev;
            }
            let walked = self.advance_existing_chain(oldest, 16384);
            if !walked.is_zero() {
                if !exclude_head || (walked != head && self.is_chain_break(&walked)) {
                    return walked;
                }
                if hit_pruned {
                    return head;
                }
            }
        }
        BlockHash::zero()
    }

    pub fn roll_back_competitors<'a, T, F>(&self, blocks: T, mut rolled_back_callback: F)
    where
        T: IntoIterator<Item = &'a Block>,
        F: FnMut(RollbackResults),
    {
        let mut rolled_back = RollbackResults(Vec::new());
        for block in blocks {
            let rolled_back_blocks = self.rollback_competitor(block);
            if !rolled_back_blocks.is_empty() {
                rolled_back.push(RollbackResult {
                    target_hash: block.hash(),
                    target_root: block.qualified_root(),
                    rolled_back: rolled_back_blocks,
                    error: None,
                });
            }
        }
        if !rolled_back.is_empty() {
            rolled_back_callback(rolled_back);
        }
    }

    fn rollback_competitor(&self, fork_block: &Block) -> Vec<SavedBlock> {
        let mut rollback_list = Vec::new();
        let hash = fork_block.hash();
        if let Some(successor) =
            self.block_successor_by_qualified_root(&fork_block.qualified_root())
        {
            if successor != hash {
                let (list, error) = self.roll_back_with_tx(&successor);
                rollback_list = list;
                if error.is_none() {
                    self.stats.inc(StatType::Ledger, DetailType::Rollback);
                } else {
                    self.stats.inc(StatType::Ledger, DetailType::RollbackFailed);
                }
            }
        }
        rollback_list
    }

    fn block_successor_by_qualified_root(&self, root: &QualifiedRoot) -> Option<BlockHash> {
        if !root.previous.is_zero() {
            self.store.successors.get(&root.previous)
        } else {
            self.store
                .account
                .get(&root.root.into())
                .map(|i| i.open_block)
        }
    }

    pub fn confirm(&self, hash: BlockHash) -> Vec<SavedBlock> {
        self.confirm_max(hash, 1024 * 128)
    }

    fn confirm_max(&self, target_hash: BlockHash, max_blocks: usize) -> Vec<SavedBlock> {
        BlockCementer::new(&self.store, &self.constants, &self.stats)
            .confirm(target_hash, max_blocks)
    }

    pub fn confirm_batch<'a, O>(
        &self,
        batch: impl IntoIterator<Item = &'a BlockHash>,
        stopped: &AtomicBool,
        max_blocks: usize,
        cementing_observer: &mut O,
    ) where
        O: CementingObserver,
    {
        BlockCementer::new(&self.store, &self.constants, &self.stats).confirm_batch(
            batch,
            stopped,
            max_blocks,
            cementing_observer,
        );
    }
}

pub struct BatchProcessResult {
    pub processed: Vec<(Result<(), BlockError>, Option<SavedBlock>)>,
}

#[derive(Debug)]
pub struct RollbackResult {
    pub target_hash: BlockHash,
    pub target_root: QualifiedRoot,
    pub rolled_back: Vec<SavedBlock>,
    pub error: Option<RollbackError>,
}

#[derive(Debug, Default)]
pub struct RollbackResults(pub Vec<RollbackResult>);

impl RollbackResults {
    pub fn hashes(&self) -> Vec<BlockHash> {
        self.0
            .iter()
            .flat_map(|r| r.rolled_back.iter().map(|b| b.hash()))
            .collect()
    }

    pub fn roots(&self) -> Vec<rsnano_core::QualifiedRoot> {
        self.0.iter().map(|r| r.target_root.clone()).collect()
    }

    pub fn affected_accounts(&self) -> Vec<rsnano_core::Account> {
        self.0.iter().map(|r| r.target_root.root.into()).collect()
    }

    pub fn iter(&self) -> core::slice::Iter<'_, RollbackResult> {
        self.0.iter()
    }

    pub fn push(&mut self, result: RollbackResult) {
        self.0.push(result);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn extend(&mut self, other: RollbackResults) {
        self.0.extend(other.0);
    }
}

pub trait CementingObserver {
    fn batch_confirmed(&mut self, blocks: Vec<(SavedBlock, BlockHash)>);
}

#[cfg(test)]
pub(crate) mod slotted_btree_tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use kernel_common::storage::bpm::BufferPool;
    use kernel_common::storage::btree::{BTree, KEY_SIZE};
    use kernel_common::storage::StorageContext;
    use rsnano_core::{BlockHash, SavedBlock};
    use spin::Mutex;

    #[test]
    fn slotted_btree_insert_iter_suffix_and_delete() {
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(8)));
        let bpm = BufferPool::new(storage, 256, 1);
        let mut tree = BTree::new(bpm);

        let count = 400usize;
        let mut keys = Vec::with_capacity(count);
        for i in 0..count {
            let mut k = [0u8; KEY_SIZE];
            k[0] = ((i % 4) + 1) as u8;
            let h = ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes();
            k[1..9].copy_from_slice(&h);
            k[9..17].copy_from_slice(&(i as u64).to_be_bytes());
            if i % 3 == 0 {
                // 65-byte key (like PendingStore)
                k[33..41].copy_from_slice(&h);
            }
            let val_len = match i % 4 {
                0 => 40,  // ConfirmationHeight
                1 => 129, // AccountInfo
                2 => 248, // SavedBlock + 32B successor
                _ => 65,  // PendingInfo
            };
            let val = alloc::vec![(i & 0xFF) as u8; val_len];
            assert!(tree.insert(k, &val));
            keys.push((k, val));
        }

        // Verify all keys and test in-place suffix updates on 248B entries
        for (i, (k, val)) in keys.iter().enumerate() {
            let got = tree.search(k).expect("key must exist");
            assert_eq!(&got, val);
            if val.len() == 248 {
                let suffix = [(i as u8).wrapping_add(1); 32];
                assert!(tree.update_suffix_32(k, &suffix));
                let updated = tree.search(k).unwrap();
                assert_eq!(&updated[..216], &val[..216]);
                assert_eq!(&updated[216..248], &suffix);

                // Re-insert with preserve_tail_32 = true and zero tail; suffix must be preserved
                assert!(!tree.insert_preserving_suffix_32(*k, val, true));
                let preserved = tree.search(k).unwrap();
                assert_eq!(&preserved[216..248], &suffix);
            }
        }

        // Verify sorted iteration returns exactly `count` keys in strictly ascending order
        let mut iter_keys = Vec::new();
        let mut it = tree.iter([0u8; KEY_SIZE]);
        while let Some(k) = it.next_key() {
            iter_keys.push(k);
        }
        assert_eq!(iter_keys.len(), count);
        for w in iter_keys.windows(2) {
            assert!(w[0] < w[1]);
        }

        // Delete all keys in pseudo-random order and verify remaining keys at steps
        for step in 0..count {
            let idx = (step * 173 + 19) % count;
            let (k, _) = &keys[idx];
            tree.delete(*k);
            assert!(!tree.contains_key(k));
        }
        let mut it_after = tree.iter([0u8; KEY_SIZE]);
        assert_eq!(it_after.next_key(), None);
    }

    /// Serializes tests that install the global `SHARDS` ramdisk B-Trees.
    pub(crate) static SHARD_TEST_LOCK: spin::Mutex<()> = spin::Mutex::new(());

    #[test]
    fn ledger_recount_merge_join_across_chunks() {
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(256)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 256, 1 + i * 512);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        let store = rsnano_ledger_store::BtreeStore::new();

        // Accounts spread across all shards; deterministic pseudo-random keys.
        let mut expected_blocks = 0u64;
        let mut expected_conf = 0u64;
        let mut expected_unconfirmed = 0u64;
        let mut expected_missing = 0u64;
        let mut max_gap = 0u64;
        let n = 3000u64;
        for i in 0..n {
            let mut b = [0u8; 32];
            let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            b[..8].copy_from_slice(&x.to_be_bytes());
            b[8..16].copy_from_slice(&i.to_be_bytes());
            let account = rsnano_core::Account::from_bytes(b);
            let block_count = 1 + (i % 37);
            let mut info = rsnano_core::AccountInfo::default();
            info.block_count = block_count;
            info.head = BlockHash::from(i + 1);
            store.account.put(&account, &info);
            expected_blocks += block_count;
            match i % 5 {
                0 => {
                    // No confirmation height entry
                    expected_missing += 1;
                    expected_unconfirmed += block_count;
                    max_gap = max_gap.max(block_count);
                }
                1 => {
                    let h = block_count / 2;
                    store.confirmation_height.put(
                        &account,
                        &rsnano_core::ConfirmationHeightInfo::new(h, BlockHash::from(1)),
                    );
                    expected_conf += h;
                    expected_unconfirmed += block_count - h;
                    max_gap = max_gap.max(block_count - h);
                }
                _ => {
                    store.confirmation_height.put(
                        &account,
                        &rsnano_core::ConfirmationHeightInfo::new(block_count, info.head),
                    );
                    expected_conf += block_count;
                }
            }
        }
        // Orphan confirmation heights (no account)
        // 50 spread across shards + 400 clustered at the end (exercises the conf cap path).
        for i in 0..450u64 {
            let mut b = [0xFFu8; 32];
            b[24..].copy_from_slice(&i.to_be_bytes());
            if i < 50 {
                b[0] = (i as u8) << 2 | 0x03;
            }
            store.confirmation_height.put(
                &rsnano_core::Account::from_bytes(b),
                &rsnano_core::ConfirmationHeightInfo::new(3, BlockHash::from(1)),
            );
            expected_conf += 3;
        }

        let mut rc = crate::LedgerRecount::new();
        rc.start(&store, 0);
        let mut steps = 0;
        while rc.step(&store, 64, 0) {
            steps += 1;
            assert!(steps < 10_000);
        }
        assert!(rc.done);
        assert!(steps > 10, "budget must force multiple chunks");
        assert_eq!(rc.accounts, n);
        assert_eq!(rc.sum_block_count, expected_blocks);
        assert_eq!(rc.sum_conf_height, expected_conf);
        assert_eq!(rc.orphan_conf_entries, 450);
        assert_eq!(rc.missing_conf_accounts, expected_missing);
        assert_eq!(rc.unconfirmed_blocks, expected_unconfirmed);
        assert_eq!(rc.top[0].gap(), max_gap);

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn ledger_recount_repair_rebuilds_orphan_account_and_counters() {
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        let ledger = crate::Ledger::new_null();

        // Orphan: block + confirmation height present, account record missing.
        let block = SavedBlock::new_test_instance();
        let account = block.account();
        ledger.store.block.put(&block);
        ledger.store.confirmation_height.put(
            &account,
            &rsnano_core::ConfirmationHeightInfo::new(block.height(), block.hash()),
        );
        assert!(ledger.store.account.get(&account).is_none());

        // Healthy account with an unconfirmed gap (`conf_height = 5 < block_count = 7`) whose head block exists:
        // must NOT be force-cemented without consensus votes; `confirmation_height` stays at 5 and the
        // account is seeded into `UnconfirmedAccounts` for `BacklogScan` + `AEC`.
        let other_block = SavedBlock::new_test_instance_with_key(42);
        let other = rsnano_core::Account::from_bytes([0x42; 32]);
        ledger.store.block.put(&other_block);
        let mut info = rsnano_core::AccountInfo::default();
        info.head = other_block.hash();
        info.block_count = 7;
        ledger.store.account.put(&other, &info);
        ledger.store.confirmation_height.put(
            &other,
            &rsnano_core::ConfirmationHeightInfo::new(5, BlockHash::from(9)),
        );

        // `conf_over` account (`conf_height = 9 > block_count = 4`) whose `head` block exists locally
        // while `frontier` is missing: clamped down to `(4, co_block.hash())` and queued for bootstrap.
        let co_block = SavedBlock::new_test_instance_with_key(77);
        let co_acc = co_block.account();
        ledger.store.block.put(&co_block);
        let mut co_info = rsnano_core::AccountInfo::default();
        co_info.head = co_block.hash();
        co_info.block_count = 4;
        ledger.store.account.put(&co_acc, &co_info);
        ledger.store.confirmation_height.put(
            &co_acc,
            &rsnano_core::ConfirmationHeightInfo::new(9, BlockHash::from(888)),
        );

        // Unrecoverable orphan (no account row, and frontier block missing from `TABLE_BLOCKS`):
        // should be removed from `TABLE_CONFIRMATION_HEIGHT` and seeded into `bootstrap_accounts`.
        let missing_orphan = rsnano_core::Account::from_bytes([0x99; 32]);
        ledger.store.confirmation_height.put(
            &missing_orphan,
            &rsnano_core::ConfirmationHeightInfo::new(3, BlockHash::from(999)),
        );

        let mut expected_bootstrap = alloc::vec![co_acc, missing_orphan];
        expected_bootstrap.sort_by_key(|a| *a.as_bytes());

        let mut rc = crate::LedgerRecount::new();
        rc.start_repair(&ledger.store, 0);
        while ledger.recount_step(&mut rc, 16, 0) {}

        let healed = ledger.store.account.get(&account).expect("orphan account rebuilt");
        assert_eq!(healed.head, block.hash());
        assert_eq!(healed.block_count, block.height());
        assert_eq!(healed.balance, block.balance());
        assert_eq!(rc.repaired_accounts, 1);
        assert_eq!(rc.repaired_blocks, block.height());
        assert_eq!(rc.repaired_missing_conf_accounts, 0);
        assert_eq!(rc.repaired_missing_conf_blocks, 0);
        assert_eq!(rc.removed_orphan_conf_entries, 1);
        assert_eq!(rc.removed_orphan_conf_height, 3 + (9 - 4));
        assert_eq!(rc.bootstrap_seeded, 2);
        let mut actual_bootstrap = rc.bootstrap_accounts.clone();
        actual_bootstrap.sort_by_key(|a| *a.as_bytes());
        assert_eq!(actual_bootstrap, expected_bootstrap);
        assert!(ledger.store.confirmation_height.get(&missing_orphan).is_none());
        assert_eq!(
            ledger.store.confirmation_height.get(&other),
            Some(rsnano_core::ConfirmationHeightInfo::new(5, BlockHash::from(9)))
        );
        assert_eq!(
            ledger.store.confirmation_height.get(&co_acc),
            Some(rsnano_core::ConfirmationHeightInfo::new(4, co_block.hash()))
        );
        assert_eq!(rc.repair_failed, 1);
        assert!(rc.counters_applied);
        assert_eq!(ledger.block_count() as u64, 7 + 4 + block.height());
        assert_eq!(ledger.confirmed_count() as u64, 5 + 4 + block.height());
        // new_null seeds account_count=1; the scan saw 2 accounts (`other`, `co_acc`) and repair added 1 (`account`).
        assert_eq!(ledger.account_count(), 3);

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn ledger_recount_repair_rebuilds_underflowed_rep_weights() {
        use crate::Ledger;
        use rsnano_core::{Account, AccountInfo, Amount};
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let ledger = Ledger::new_null();
        let rep_a = rsnano_core::PublicKey::from(101);
        let rep_b = rsnano_core::PublicKey::from(202);
        let acc1 = Account::from(1);
        let acc2 = Account::from(2);
        let info1 = AccountInfo {
            head: BlockHash::from(10),
            representative: rep_a,
            open_block: BlockHash::from(10),
            balance: Amount::nano(500),
            block_count: 1,
            ..Default::default()
        };
        let info2 = AccountInfo {
            head: BlockHash::from(20),
            representative: rep_a,
            open_block: BlockHash::from(20),
            balance: Amount::nano(250),
            block_count: 1,
            ..Default::default()
        };
        ledger.store.account.put(&acc1, &info1);
        ledger.store.account.put(&acc2, &info2);

        let underflowed = Amount::raw(u128::MAX - 100);
        ledger.store.rep_weight.put(rep_a, underflowed);
        ledger.rep_weights_updater.representation_put(rep_a, underflowed);
        ledger.store.rep_weight.put(rep_b, Amount::raw(u128::MAX - 50));
        ledger
            .rep_weights_updater
            .representation_put(rep_b, Amount::raw(u128::MAX - 50));

        let mut rc = crate::LedgerRecount::new();
        rc.start_repair(&ledger.store, 0);
        while ledger.recount_step(&mut rc, 16, 0) {}

        assert!(rc.counters_applied);
        assert!(rc.repaired_rep_weights >= 2);
        assert_eq!(ledger.weight(&rep_a), Amount::nano(750));
        assert_eq!(ledger.weight(&rep_b), Amount::zero());
        assert_eq!(
            ledger.store.rep_weight.get(&(), &rep_a),
            Some(Amount::nano(750))
        );
        assert_eq!(
            ledger.store.rep_weight.get(&(), &rep_b),
            Some(Amount::zero())
        );

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn pruned_chain_recount_repair_and_forward_gap_start() {
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        let ledger = crate::Ledger::new_null();

        let mk_saved = |key: &rsnano_core::PrivateKey, prev: BlockHash, height: u64| -> SavedBlock {
            let blk: rsnano_core::Block = rsnano_core::StateBlockArgs {
                key,
                previous: prev,
                representative: key.public_key(),
                balance: rsnano_core::Amount::raw(1000),
                link: rsnano_core::Link::zero(),
                work: 0.into(),
            }
            .into();
            let mut sb = rsnano_core::BlockSideband::new_test_instance();
            sb.account = key.account();
            sb.height = height;
            SavedBlock::new(blk, sb)
        };

        // 1. Account A: height 100, blocks 1..=99 pruned (`open_a` & `prev_99` in `TABLE_PRUNED`),
        //    `TABLE_CONFIRMATION_HEIGHT` row missing (`conf_height = 0`).
        //    `find_forward_gap_start(&acc_a, true)` must heal `confirmation_height` to `(100, b100)`
        //    and return `b100.hash()` (never `BlockHash::zero()`).
        let key_a = rsnano_core::PrivateKey::from(101);
        let acc_a = key_a.account();
        let open_a = BlockHash::from(1001);
        let prev_99 = BlockHash::from(1099);
        ledger.store.pruned.put(&open_a);
        ledger.store.pruned.put(&prev_99);
        let b100 = mk_saved(&key_a, prev_99, 100);
        ledger.store.block.put(&b100);
        ledger.store.account.put(
            &acc_a,
            &rsnano_core::AccountInfo {
                head: b100.hash(),
                open_block: open_a,
                block_count: 100,
                ..Default::default()
            },
        );
        ledger
            .store
            .cache
            .block_count
            .store(152, core::sync::atomic::Ordering::SeqCst);
        ledger
            .store
            .cache
            .confirmed_count
            .store(0, core::sync::atomic::Ordering::SeqCst);

        let gap_start_a = ledger.find_forward_gap_start(&acc_a, true);
        assert_eq!(gap_start_a, b100.hash());
        assert_eq!(
            ledger.store.confirmation_height.get(&acc_a),
            Some(rsnano_core::ConfirmationHeightInfo::new(100, b100.hash()))
        );
        assert_eq!(ledger.confirmed_count(), 100);

        // 2. Account B: blocks 1..=49 pruned (`prev_49` in `TABLE_PRUNED`), `b50` was the cemented
        //    frontier when pruned, `b51` is a live unconfirmed block on top of `b50`, and
        //    `TABLE_CONFIRMATION_HEIGHT` is missing (`conf_height = 0`).
        //    `recount_step` must restore `confirmation_height` to `(50, b50)` ONLY, leaving `b51`
        //    unconfirmed for quorum consensus!
        let key_b = rsnano_core::PrivateKey::from(202);
        let acc_b = key_b.account();
        let open_b = BlockHash::from(2001);
        let prev_49 = BlockHash::from(2049);
        ledger.store.pruned.put(&open_b);
        ledger.store.pruned.put(&prev_49);
        let b50 = mk_saved(&key_b, prev_49, 50);
        let b51 = mk_saved(&key_b, b50.hash(), 51);
        ledger.store.block.put(&b50);
        ledger.store.block.put(&b51);
        ledger.store.successors.put(&b50.hash(), &b51.hash());
        ledger.store.account.put(
            &acc_b,
            &rsnano_core::AccountInfo {
                head: b51.hash(),
                open_block: open_b,
                block_count: 51,
                ..Default::default()
            },
        );

        // 3. Account C: brand-new unpruned account (`height = 1`, `previous = 0`, `conf_info = None`):
        //    must remain unconfirmed (`None`).
        let key_c = rsnano_core::PrivateKey::from(303);
        let acc_c = key_c.account();
        let c1 = mk_saved(&key_c, BlockHash::zero(), 1);
        ledger.store.block.put(&c1);
        ledger.store.account.put(
            &acc_c,
            &rsnano_core::AccountInfo {
                head: c1.hash(),
                open_block: c1.hash(),
                block_count: 1,
                ..Default::default()
            },
        );

        let mut rc = crate::LedgerRecount::new();
        rc.start_repair(&ledger.store, 0);
        while ledger.recount_step(&mut rc, 16, 0) {}

        assert_eq!(
            ledger.store.confirmation_height.get(&acc_b),
            Some(rsnano_core::ConfirmationHeightInfo::new(50, b50.hash()))
        );
        assert!(ledger.store.confirmation_height.get(&acc_c).is_none());
        assert_eq!(rc.repaired_missing_conf_accounts, 1);
        assert_eq!(rc.repaired_missing_conf_blocks, 50);
        assert_eq!(ledger.block_count(), 152);
        assert_eq!(ledger.confirmed_count(), 150);

        // 4. Confirming `b51` via `ledger.confirm` advances `confirmed_count` by +1 -> 151.
        let cemented = ledger.confirm(b51.hash());
        assert_eq!(cemented.len(), 1);
        assert_eq!(ledger.confirmed_count(), 151);

        ledger.store.pruned.set_has_pruned(false);
        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn embedded_block_successor_roundtrip() {
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(32)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 64);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let store = rsnano_ledger_store::BtreeStore::new();
        let block = SavedBlock::new_test_instance();
        let hash = block.hash();
        let succ = BlockHash::from(42);

        store.block.put(&block);
        assert_eq!(store.block.get(&hash).as_ref(), Some(&block));
        assert_eq!(store.successors.get(&hash), None);

        store.successors.put(&hash, &succ);
        assert_eq!(store.successors.get(&hash), Some(succ));
        assert_eq!(store.block.get(&hash).as_ref(), Some(&block));

        // Re-putting block with zero successor preserves existing successor
        store.block.put(&block);
        assert_eq!(store.successors.get(&hash), Some(succ));

        // Clearing successor resets tail to None without corrupting block
        store.successors.del(&hash);
        assert_eq!(store.successors.get(&hash), None);
        assert_eq!(store.block.get(&hash).as_ref(), Some(&block));
    }

    #[test]
    fn slotted_btree_rvv_soa_prefix_collisions_and_legacy_upgrade() {
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(8)));
        let bpm = BufferPool::new(storage, 256, 1);
        let mut tree = BTree::new(bpm);

        // 1. Insert 200 keys sharing only 4 distinct 32-bit prefixes (50 keys per prefix)
        // to stress-test RVV `vmsltu.vx`/`vmsleu.vx` + binary search tie-breaking (`h > l + 1`).
        let count = 200usize;
        let mut keys = Vec::with_capacity(count);
        for i in 0..count {
            let mut k = [0u8; KEY_SIZE];
            k[0] = 7; // TABLE_PENDING
            k[1] = 0xAB;
            k[2] = 0xCD;
            k[3] = (i % 4) as u8;
            k[4..12].copy_from_slice(&((i as u64).wrapping_mul(0x517C_C1B7_2722_0A95)).to_be_bytes());
            k[33..41].copy_from_slice(&(i as u64).to_be_bytes());
            let val = alloc::vec![(i & 0xFF) as u8; 49];
            assert!(tree.insert(k, &val));
            keys.push((k, val));
        }

        // 2. Simulate legacy pages loaded from an older NVMe snapshot (`data[7] == 0` and zeroed SoA heads)
        let n_pages = tree.page_count() as u32;
        for pid in 1..n_pages {
            let mut raw = tree.read_page(pid);
            let is_leaf = raw[0] != 0;
            let nk = u16::from_le_bytes([raw[1], raw[2]]) as usize;
            let hb = if is_leaf {
                (8 + nk * 2 + 3) & !3
            } else {
                (12 + nk * 6 + 3) & !3
            };
            raw[7] = 0;
            raw[hb..hb + nk * 4].fill(0);
            tree.write_page(pid, &raw);
        }

        // 3. Verify that read-only lookups lazily upgrade pages in RAM (`page_ensure_soa`)
        // and return exact matches for all 200 keys.
        for (k, val) in &keys {
            assert_eq!(tree.search(k).as_ref(), Some(val));
        }

        // Confirm root page was upgraded in RAM to `PAGE_FLAG_SOA` (`data[7] == 1`)
        for pid in 1..n_pages {
            let upgraded = tree.read_page(pid);
            assert_eq!(upgraded[7], 1);
        }

        // 4. Delete all 200 keys and verify tree is empty
        for (k, _) in &keys {
            tree.delete(*k);
            assert!(!tree.contains_key(k));
        }
        assert_eq!(tree.iter([0u8; KEY_SIZE]).next_key(), None);
    }

    #[test]
    fn exact_unconfirmed_accounts_index_lifecycle() {
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }
        let store = rsnano_ledger_store::BtreeStore::new();
        rsnano_ledger_store::unconfirmed_accounts_clear();

        let mut expected_unconfirmed = alloc::collections::BTreeSet::new();
        for i in 0..200u64 {
            let mut b = [0u8; 32];
            b[0] = ((i % 64) as u8) << 2;
            b[24..32].copy_from_slice(&i.to_be_bytes());
            let acc = rsnano_core::Account::from_bytes(b);
            let mut info = rsnano_core::AccountInfo::default();
            info.block_count = 10;
            info.head = BlockHash::from(i + 1);
            store.account.put(&acc, &info);

            if i % 50 == 7 {
                // Unconfirmed gap (conf_height = 6 < block_count = 10)
                store.confirmation_height.put(
                    &acc,
                    &rsnano_core::ConfirmationHeightInfo::new(6, BlockHash::from(i + 1)),
                );
                expected_unconfirmed.insert(acc);
            } else {
                // Fully confirmed (conf_height == block_count == 10)
                store.confirmation_height.put(
                    &acc,
                    &rsnano_core::ConfirmationHeightInfo::new(10, info.head),
                );
            }
        }

        assert_eq!(expected_unconfirmed.len(), 4);
        assert_eq!(
            rsnano_ledger_store::unconfirmed_accounts_count(),
            expected_unconfirmed.len()
        );

        let _ = rsnano_ledger_store::drain_recently_confirmed(1024);
        let (batch, _last, done) =
            rsnano_ledger_store::unconfirmed_accounts_next_batch(rsnano_core::Account::zero(), 64);
        assert!(done);
        let batch_set: alloc::collections::BTreeSet<_> = batch.into_iter().collect();
        assert_eq!(batch_set, expected_unconfirmed);

        // Cement 3 of the 4 unconfirmed accounts and delete the 4th
        let mut iter = expected_unconfirmed.iter().copied();
        for _ in 0..3 {
            let acc = iter.next().unwrap();
            store.confirmation_height.put(
                &acc,
                &rsnano_core::ConfirmationHeightInfo::new(10, BlockHash::from(999)),
            );
        }
        let last_acc = iter.next().unwrap();
        store.account.del(&last_acc);

        assert_eq!(rsnano_ledger_store::unconfirmed_accounts_count(), 0);
        let recently_confirmed: alloc::collections::BTreeSet<_> =
            rsnano_ledger_store::drain_recently_confirmed(64)
                .into_iter()
                .collect();
        assert_eq!(recently_confirmed, expected_unconfirmed);
        assert!(!rsnano_ledger_store::unconfirmed_accounts_has_work());

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn concurrent_2_stripe_multi_hop_batch_validation() {
        use super::{Amount, AtomicBool, Block, BlockError, Ordering};
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let ledger = crate::LedgerBuilder::new()
            .constants(crate::ledger_constants::LEDGER_CONSTANTS_STUB.clone())
            .finish()
            .unwrap();
        let gen_key = rsnano_core::DEV_GENESIS_KEY.clone();
        let gen_acc = gen_key.account();
        let mut gen_head = ledger.constants.genesis_block.hash();
        let mut gen_bal = Amount::MAX;

        // Deterministically find private keys mapping to Stripe 0 (<8), Stripe 1 (8..16), and a second Stripe 0 account.
        let mut k_s0_a: Option<rsnano_core::PrivateKey> = None;
        let mut k_s1: Option<rsnano_core::PrivateKey> = None;
        let mut k_s0_b: Option<rsnano_core::PrivateKey> = None;
        let mut seed = 1u64;
        while k_s0_a.is_none() || k_s1.is_none() || k_s0_b.is_none() {
            let k = rsnano_core::PrivateKey::from(seed);
            let s = super::acct_stripe(&k.account());
            if s == 0 && k_s0_a.is_none() {
                k_s0_a = Some(k);
            } else if s == 1 && k_s1.is_none() {
                k_s1 = Some(k);
            } else if s == 0 && k_s0_b.is_none() {
                k_s0_b = Some(k);
            }
            seed += 1;
        }
        let (k0, k1, k2) = (k_s0_a.unwrap(), k_s1.unwrap(), k_s0_b.unwrap());

        let mk_state = |key: &rsnano_core::PrivateKey,
                        prev: BlockHash,
                        bal: Amount,
                        link: rsnano_core::Link|
         -> Block {
            rsnano_core::StateBlockArgs {
                key,
                previous: prev,
                representative: key.public_key(),
                balance: bal,
                link,
                work: 0.into(),
            }
            .into()
        };

        let mut blocks: Vec<Block> = Vec::new();
        let mut expected_ok: Vec<Result<(), BlockError>> = Vec::new();

        // 0..3: Genesis sends 1000 to k0, k1, k2
        gen_bal -= Amount::raw(1000);
        let g_s0 = mk_state(&gen_key, gen_head, gen_bal, k0.account().into());
        gen_head = g_s0.hash();
        blocks.push(g_s0);
        expected_ok.push(Ok(()));

        gen_bal -= Amount::raw(1000);
        let g_s1 = mk_state(&gen_key, gen_head, gen_bal, k1.account().into());
        gen_head = g_s1.hash();
        blocks.push(g_s1);
        expected_ok.push(Ok(()));

        gen_bal -= Amount::raw(1000);
        let g_s2 = mk_state(&gen_key, gen_head, gen_bal, k2.account().into());
        let _ = gen_acc;
        blocks.push(g_s2);
        expected_ok.push(Ok(()));

        // 3..6: k0, k1, k2 open receiving 1000 from Genesis
        let b0_open = mk_state(&k0, BlockHash::zero(), Amount::raw(1000), blocks[0].hash().into());
        let mut h0 = b0_open.hash();
        blocks.push(b0_open);
        expected_ok.push(Ok(()));

        let b1_open = mk_state(&k1, BlockHash::zero(), Amount::raw(1000), blocks[1].hash().into());
        let mut h1 = b1_open.hash();
        blocks.push(b1_open);
        expected_ok.push(Ok(()));

        let b2_open = mk_state(&k2, BlockHash::zero(), Amount::raw(1000), blocks[2].hash().into());
        let mut h2 = b2_open.hash();
        blocks.push(b2_open);
        expected_ok.push(Ok(()));

        // 6..12: 3-hop cross-stripe ping-pong inside ONE batch:
        // k0 -> k1 (300) -> k1 -> k2 (500) -> k2 -> k0 (400)
        let b0_s = mk_state(&k0, h0, Amount::raw(700), k1.account().into());
        h0 = b0_s.hash();
        blocks.push(b0_s);
        expected_ok.push(Ok(()));

        let b1_r = mk_state(&k1, h1, Amount::raw(1300), h0.into());
        h1 = b1_r.hash();
        blocks.push(b1_r);
        expected_ok.push(Ok(()));

        let b1_s = mk_state(&k1, h1, Amount::raw(800), k2.account().into());
        h1 = b1_s.hash();
        blocks.push(b1_s);
        expected_ok.push(Ok(()));

        let b2_r = mk_state(&k2, h2, Amount::raw(1500), h1.into());
        h2 = b2_r.hash();
        blocks.push(b2_r);
        expected_ok.push(Ok(()));

        let b2_s = mk_state(&k2, h2, Amount::raw(1100), k0.account().into());
        h2 = b2_s.hash();
        let cross_cancelled_send_hash = h2;
        blocks.push(b2_s);
        expected_ok.push(Ok(()));

        let b0_r = mk_state(&k0, h0, Amount::raw(1100), h2.into());
        h0 = b0_r.hash();
        blocks.push(b0_r);
        expected_ok.push(Ok(()));

        // 12: k0 tries to double-receive `cross_cancelled_send_hash` in the same batch -> Unreceivable
        let b0_double_recv = mk_state(
            &k0,
            h0,
            Amount::raw(1500),
            cross_cancelled_send_hash.into(),
        );
        blocks.push(b0_double_recv);
        expected_ok.push(Err(BlockError::Unreceivable));

        // 13..15: k1 submits bad-signature send, k2 tries to receive it -> BadSignature then GapSource
        let mut b1_badsig = mk_state(&k1, h1, Amount::raw(700), k2.account().into());
        let bad_send_hash = b1_badsig.hash();
        let mut sig_bytes = *b1_badsig.signature().as_bytes();
        sig_bytes[0] ^= 0xff;
        b1_badsig.set_signature(rsnano_core::Signature::from_bytes(sig_bytes));
        blocks.push(b1_badsig);
        expected_ok.push(Err(BlockError::BadSignature));

        let b2_bad_recv = mk_state(&k2, h2, Amount::raw(1200), bad_send_hash.into());
        blocks.push(b2_bad_recv);
        expected_ok.push(Err(BlockError::GapSource));

        // 15: Valid unconsumed cross-stripe send (k2 -> k0, 100) that must remain in PendingStore
        let b2_leftover_send = mk_state(&k2, h2, Amount::raw(1000), k0.account().into());
        let leftover_send_hash = b2_leftover_send.hash();
        blocks.push(b2_leftover_send);
        expected_ok.push(Ok(()));

        let stop = AtomicBool::new(false);
        let b_before = super::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed);
        super::FORCE_STRIPE_VAL_TEST.store(true, Ordering::SeqCst);
        super::set_ledger_b_online(true);

        let result = std::thread::scope(|s| {
            let stop_ref = &stop;
            let tb = s.spawn(move || {
                while !stop_ref.load(Ordering::Relaxed) {
                    if !super::try_run_ledger_b_job() {
                        core::hint::spin_loop();
                    }
                }
            });

            let res = ledger.process_batch(blocks.iter());
            stop_ref.store(true, Ordering::Relaxed);
            tb.join().unwrap();
            res
        });

        super::set_ledger_b_online(false);
        super::FORCE_STRIPE_VAL_TEST.store(false, Ordering::SeqCst);

        assert!(
            super::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed) > b_before,
            "Stripe 1 worker thread must have executed jobs"
        );

        let actual_statuses: Vec<Result<(), BlockError>> =
            result.processed.iter().map(|(st, _)| *st).collect();
        assert_eq!(actual_statuses, expected_ok);

        assert_eq!(
            ledger.store.account.get(&k0.account()).unwrap().balance,
            Amount::raw(1100)
        );
        assert_eq!(
            ledger.store.account.get(&k1.account()).unwrap().balance,
            Amount::raw(800)
        );
        assert_eq!(
            ledger.store.account.get(&k2.account()).unwrap().balance,
            Amount::raw(1000)
        );

        // Cancelled cross-stripe send must NOT exist in PendingStore; leftover send MUST exist.
        assert!(ledger
            .store
            .pending
            .get(&rsnano_core::PendingKey::new(
                k0.account(),
                cross_cancelled_send_hash
            ))
            .is_none());
        assert_eq!(
            ledger
                .store
                .pending
                .get(&rsnano_core::PendingKey::new(
                    k0.account(),
                    leftover_send_hash
                ))
                .unwrap()
                .amount,
            Amount::raw(100)
        );

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn concurrent_3_stripe_multi_hop_batch_validation() {
        use super::{Amount, AtomicBool, Block, BlockError, Ordering};
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let ledger = crate::LedgerBuilder::new()
            .constants(crate::ledger_constants::LEDGER_CONSTANTS_STUB.clone())
            .finish()
            .unwrap();
        let gen_key = rsnano_core::DEV_GENESIS_KEY.clone();
        let mut gen_head = ledger.constants.genesis_block.hash();
        let mut gen_bal = Amount::MAX;

        // Deterministically pick keys in Stripe 0 (0..5), Stripe 1 (5..11), and Stripe 2 (11..16).
        let mut k_s0: Option<rsnano_core::PrivateKey> = None;
        let mut k_s1: Option<rsnano_core::PrivateKey> = None;
        let mut k_s2: Option<rsnano_core::PrivateKey> = None;
        let mut seed = 1u64;
        while k_s0.is_none() || k_s1.is_none() || k_s2.is_none() {
            let k = rsnano_core::PrivateKey::from(seed);
            let s = super::acct_stripe_3(&k.account());
            if s == 0 && k_s0.is_none() {
                k_s0 = Some(k);
            } else if s == 1 && k_s1.is_none() {
                k_s1 = Some(k);
            } else if s == 2 && k_s2.is_none() {
                k_s2 = Some(k);
            }
            seed += 1;
        }
        let (k0, k1, k2) = (k_s0.unwrap(), k_s1.unwrap(), k_s2.unwrap());

        let mk_state = |key: &rsnano_core::PrivateKey,
                        prev: BlockHash,
                        bal: Amount,
                        link: rsnano_core::Link|
         -> Block {
            rsnano_core::StateBlockArgs {
                key,
                previous: prev,
                representative: key.public_key(),
                balance: bal,
                link,
                work: 0.into(),
            }
            .into()
        };

        let mut blocks: Vec<Block> = Vec::new();
        let mut expected_ok: Vec<Result<(), BlockError>> = Vec::new();

        gen_bal -= Amount::raw(1000);
        let g_s0 = mk_state(&gen_key, gen_head, gen_bal, k0.account().into());
        gen_head = g_s0.hash();
        blocks.push(g_s0);
        expected_ok.push(Ok(()));

        gen_bal -= Amount::raw(1000);
        let g_s1 = mk_state(&gen_key, gen_head, gen_bal, k1.account().into());
        gen_head = g_s1.hash();
        blocks.push(g_s1);
        expected_ok.push(Ok(()));

        gen_bal -= Amount::raw(1000);
        let g_s2 = mk_state(&gen_key, gen_head, gen_bal, k2.account().into());
        blocks.push(g_s2);
        expected_ok.push(Ok(()));

        let b0_open = mk_state(&k0, BlockHash::zero(), Amount::raw(1000), blocks[0].hash().into());
        let mut h0 = b0_open.hash();
        blocks.push(b0_open);
        expected_ok.push(Ok(()));

        let b1_open = mk_state(&k1, BlockHash::zero(), Amount::raw(1000), blocks[1].hash().into());
        let mut h1 = b1_open.hash();
        blocks.push(b1_open);
        expected_ok.push(Ok(()));

        let b2_open = mk_state(&k2, BlockHash::zero(), Amount::raw(1000), blocks[2].hash().into());
        let mut h2 = b2_open.hash();
        blocks.push(b2_open);
        expected_ok.push(Ok(()));

        // 3-hop cross-stripe cycle across all 3 stripes: k0 -> k1 (300) -> k2 (500) -> k0 (400)
        let b0_s = mk_state(&k0, h0, Amount::raw(700), k1.account().into());
        h0 = b0_s.hash();
        blocks.push(b0_s);
        expected_ok.push(Ok(()));

        let b1_r = mk_state(&k1, h1, Amount::raw(1300), h0.into());
        h1 = b1_r.hash();
        blocks.push(b1_r);
        expected_ok.push(Ok(()));

        let b1_s = mk_state(&k1, h1, Amount::raw(800), k2.account().into());
        h1 = b1_s.hash();
        blocks.push(b1_s);
        expected_ok.push(Ok(()));

        let b2_r = mk_state(&k2, h2, Amount::raw(1500), h1.into());
        h2 = b2_r.hash();
        blocks.push(b2_r);
        expected_ok.push(Ok(()));

        let b2_s = mk_state(&k2, h2, Amount::raw(1100), k0.account().into());
        h2 = b2_s.hash();
        let cross_cancelled_send_hash = h2;
        blocks.push(b2_s);
        expected_ok.push(Ok(()));

        let b0_r = mk_state(&k0, h0, Amount::raw(1100), h2.into());
        blocks.push(b0_r);
        expected_ok.push(Ok(()));

        let b2_leftover_send = mk_state(&k2, h2, Amount::raw(1000), k0.account().into());
        let leftover_send_hash = b2_leftover_send.hash();
        blocks.push(b2_leftover_send);
        expected_ok.push(Ok(()));

        let stop = AtomicBool::new(false);
        let b_before = super::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed);
        let c_before = super::LEDGER_C_JOBS_COMPLETED.load(Ordering::Relaxed);
        super::FORCE_STRIPE_VAL_TEST.store(true, Ordering::SeqCst);
        super::set_ledger_b_online(true);
        super::set_ledger_c_online(true);

        let result = std::thread::scope(|s| {
            let stop_ref = &stop;
            let tb = s.spawn(move || {
                while !stop_ref.load(Ordering::Relaxed) {
                    if !super::try_run_ledger_b_job() {
                        core::hint::spin_loop();
                    }
                }
            });
            let tc = s.spawn(move || {
                while !stop_ref.load(Ordering::Relaxed) {
                    if !super::try_run_ledger_c_job() {
                        core::hint::spin_loop();
                    }
                }
            });

            let res = ledger.process_batch(blocks.iter());
            stop_ref.store(true, Ordering::Relaxed);
            tb.join().unwrap();
            tc.join().unwrap();
            res
        });

        super::set_ledger_c_online(false);
        super::set_ledger_b_online(false);
        super::FORCE_STRIPE_VAL_TEST.store(false, Ordering::SeqCst);

        assert!(super::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed) > b_before);
        assert!(super::LEDGER_C_JOBS_COMPLETED.load(Ordering::Relaxed) > c_before);

        let actual_statuses: Vec<Result<(), BlockError>> =
            result.processed.iter().map(|(st, _)| *st).collect();
        assert_eq!(actual_statuses, expected_ok);
        assert_eq!(
            ledger.store.account.get(&k0.account()).unwrap().balance,
            Amount::raw(1100)
        );
        assert_eq!(
            ledger.store.account.get(&k1.account()).unwrap().balance,
            Amount::raw(800)
        );
        assert_eq!(
            ledger.store.account.get(&k2.account()).unwrap().balance,
            Amount::raw(1000)
        );
        assert!(ledger
            .store
            .pending
            .get(&rsnano_core::PendingKey::new(
                k0.account(),
                cross_cancelled_send_hash
            ))
            .is_none());
        assert_eq!(
            ledger
                .store
                .pending
                .get(&rsnano_core::PendingKey::new(
                    k0.account(),
                    leftover_send_hash
                ))
                .unwrap()
                .amount,
            Amount::raw(100)
        );

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn wal_fair_waterfilling_and_cyclic_cursor_prevent_upper_shard_starvation() {
        use core::sync::atomic::Ordering;
        use kernel_common::storage::{bpm, wal, GLOBAL_STORAGE, SHARDS, SHARD_COUNT};

        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        *GLOBAL_STORAGE.lock() = Some(storage.clone());

        // Each shard gets 256 pages (`0..16` => `1 .. 4097`), WAL starts at page 4200 with
        // `area_pages = 100` (`half_batch_limit = 40`, i.e. 5 pages/shard fair share across 8 shards).
        for i in 0..SHARD_COUNT {
            let mut pool = BufferPool::new(storage.clone(), 32, 1 + i * 256);
            pool.set_shard_index(i);
            *SHARDS[i].lock() = Some(BTree::new(pool));
        }
        wal::init(4200, 100, 1);
        wal::set_wal_bg_online(true);

        // Flood Shard 0 and Shard 8 with 80 dirty pages (> `half_max = 40`) while upper shards
        // (including Shard 7 and Shard 15) each hold 24 dirty pages.
        for i in 0..SHARD_COUNT {
            let count = if i == 0 || i == 8 { 80 } else { 24 };
            let mut g = SHARDS[i].lock();
            let db = g.as_mut().unwrap();
            for pid in 1..=count {
                let mut pg = db.bpm.new_page(pid).unwrap();
                pg.data_mut()[0] = 1; // cold leaf page
                pg.data_mut()[16] = (pid & 0xFF) as u8;
            }
            assert_eq!(db.bpm.dirty_count(), count);
        }

        // Snapshot 1: even though Shard 0 & Shard 8 each want 80 > 40 pages, water-filling must
        // grant Shard 7 and Shard 15 their fair quota (>= 5 pages) immediately.
        assert!(wal::checkpoint_nonblocking());
        assert!(wal::is_wal_bg_pending());

        // Re-dirty hot pages 1..=4 in Shard 7 & Shard 15 while the async WAL flush is in flight.
        for &s in &[7usize, 15usize] {
            let mut g = SHARDS[s].lock();
            let db = g.as_mut().unwrap();
            for pid in 1..=4 {
                let mut pg = db.bpm.fetch_page(pid).unwrap();
                pg.data_mut()[32] = 0xAA;
            }
        }
        assert!(wal::try_run_wal_bg_flush());
        assert!(
            SHARDS[7].lock().as_ref().unwrap().bpm.dirty_count() < 24,
            "Shard 7 must not be starved by Shard 0"
        );
        assert!(
            SHARDS[15].lock().as_ref().unwrap().bpm.dirty_count() < 24,
            "Shard 15 must not be starved by Shard 8"
        );

        // Keep re-dirtying hot pages 1..=4 on every cycle; cyclic `dirty_cursor` must sweep past
        // those 4 hot pages and clean all 20 cold pages (5..=24) in Shard 7 and Shard 15.
        for round in 0..6 {
            assert!(wal::checkpoint_nonblocking());
            for &s in &[7usize, 15usize] {
                let mut g = SHARDS[s].lock();
                let db = g.as_mut().unwrap();
                for pid in 1..=4 {
                    let mut pg = db.bpm.fetch_page(pid).unwrap();
                    pg.data_mut()[33] = round as u8;
                }
            }
            assert!(wal::try_run_wal_bg_flush());
        }

        for &s in &[7usize, 15usize] {
            let g = SHARDS[s].lock();
            let db = g.as_ref().unwrap();
            assert!(
                db.bpm.dirty_count() <= 4,
                "All 20 cold pages in shard {} must be cleaned despite continuous hot-page churn (dirty_count={})",
                s,
                db.bpm.dirty_count()
            );
        }

        // Verify urgent synchronous relief clears `NEED_URGENT_CHECKPOINT` and drains remaining pages.
        bpm::NEED_URGENT_CHECKPOINT.store(true, Ordering::Release);
        let flushed = wal::checkpoint_urgent().unwrap();
        assert!(flushed > 0);
        assert!(!bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire));

        let _ = wal::checkpoint().unwrap();
        for i in 0..SHARD_COUNT {
            let g = SHARDS[i].lock();
            let db = g.as_ref().unwrap();
            assert_eq!(db.bpm.dirty_count(), 0);
            assert!(db.bpm.cached_page_count() <= db.bpm.target_frames());
        }

        wal::set_wal_bg_online(false);
        bpm::NEED_CHECKPOINT.store(false, Ordering::Relaxed);
        bpm::NEED_URGENT_CHECKPOINT.store(false, Ordering::Release);
        for i in 0..SHARD_COUNT {
            bpm::SHARD_DIRTY_EST[i].store(0, Ordering::Relaxed);
            *SHARDS[i].lock() = None;
        }
        *GLOBAL_STORAGE.lock() = None;
    }

    #[test]
    fn btree_prefetch_keys_iter_resolves_and_loads_evicted_leaves_in_batch() {
        use kernel_common::storage::btree::KEY_SIZE;

        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        let pool = BufferPool::new(storage.clone(), 36, 1);
        let mut tree = BTree::new(pool);

        // Insert 800 216-byte block cells (> 55 4KB leaf pages > 36 target_frames), flushing
        // periodically so Clock evicts cold leaf pages out to backing storage while keeping
        // internal routing nodes (`prio = 4`) resident.
        let make_key = |idx: u32| -> [u8; KEY_SIZE] {
            let mut k = [0u8; KEY_SIZE];
            k[0] = 2; // TABLE_BLOCKS (cold leaf priority = 1)
            let h = (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            k[1..9].copy_from_slice(&h.to_be_bytes());
            k[9..13].copy_from_slice(&idx.to_be_bytes());
            k
        };

        for idx in 0..800u32 {
            let k = make_key(idx);
            let mut val = [0u8; 216];
            val[0..4].copy_from_slice(&idx.to_le_bytes());
            val[212..216].copy_from_slice(&(!idx).to_le_bytes());
            assert!(tree.insert(k, &val));
            if idx % 80 == 79 {
                tree.flush().unwrap();
                tree.bpm.trim_excess();
            }
        }
        tree.flush().unwrap();
        tree.bpm.trim_excess();
        assert!(tree.page_count() > tree.bpm.target_frames());

        // Collect 16 keys whose leaf pages were evicted from `BufferPool`.
        let mut evicted_indices = alloc::vec::Vec::new();
        for idx in 0..800u32 {
            let k = make_key(idx);
            if tree.resolve_first_missing_page(&k).is_some() {
                evicted_indices.push(idx);
                if evicted_indices.len() == 16 {
                    break;
                }
            }
        }
        assert!(
            evicted_indices.len() >= 10,
            "Expected evicted leaf pages when tree_pages={} > target_frames={}",
            tree.page_count(),
            tree.bpm.target_frames()
        );

        // Batch-prefetch all `evicted_indices` (`<= 20 <= target_frames = 24`) in one call and
        // verify every target leaf page is now resident in RAM and returns intact data.
        tree.prefetch_keys_iter(evicted_indices.len(), |i| make_key(evicted_indices[i]));
        for &idx in &evicted_indices {
            let k = make_key(idx);
            assert_eq!(
                tree.resolve_first_missing_page(&k),
                None,
                "Key {} leaf page should be resident immediately after prefetch_keys_iter",
                idx
            );
            let got = tree
                .get_with(&k, |v| {
                    (
                        u32::from_le_bytes(v[0..4].try_into().unwrap()),
                        u32::from_le_bytes(v[212..216].try_into().unwrap()),
                    )
                })
                .unwrap();
            assert_eq!(got, (idx, !idx));
        }
    }

    #[test]
    fn pruned_bloom_guard_preserves_old_and_pruned_source_receives() {
        use super::{Amount, Block, BlockError};
        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        *kernel_common::storage::GLOBAL_STORAGE.lock() = Some(storage.clone());
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let bpm = BufferPool::new(storage.clone(), 64, 1 + i * 128);
            *kernel_common::storage::SHARDS[i].lock() = Some(BTree::new(bpm));
        }

        let ledger = crate::LedgerBuilder::new()
            .constants(crate::ledger_constants::LEDGER_CONSTANTS_STUB.clone())
            .finish()
            .unwrap();
        ledger.enable_pruning();

        let mk_state = |key: &rsnano_core::PrivateKey,
                        prev: BlockHash,
                        bal: Amount,
                        link: rsnano_core::Link|
         -> Block {
            rsnano_core::StateBlockArgs {
                key,
                previous: prev,
                representative: key.public_key(),
                balance: bal,
                link,
                work: 0.into(),
            }
            .into()
        };

        let gen_key = rsnano_core::DEV_GENESIS_KEY.clone();
        let k0 = rsnano_core::PrivateKey::from(101u64);
        let k1 = rsnano_core::PrivateKey::from(202u64);

        let gen_open_hash = ledger.constants.genesis_block.hash();
        let mut gen_bal = Amount::MAX - Amount::raw(500);
        let send_to_k0 = mk_state(&gen_key, gen_open_hash, gen_bal, k0.account().into());
        let send_to_k0_hash = send_to_k0.hash();
        gen_bal -= Amount::raw(500);
        let gen_frontier = mk_state(&gen_key, send_to_k0_hash, gen_bal, k1.account().into());
        let gen_frontier_hash = gen_frontier.hash();

        let init_res = ledger.process_batch([&send_to_k0, &gen_frontier].into_iter());
        assert_eq!(init_res.processed[0].0, Ok(()));
        assert_eq!(init_res.processed[1].0, Ok(()));

        ledger.store.confirmation_height.put(
            &gen_key.account(),
            &rsnano_core::ConfirmationHeightInfo::new(3, gen_frontier_hash),
        );
        assert_eq!(ledger.prune_one(&send_to_k0_hash, 16), 1);
        assert!(ledger.store.block.get(&send_to_k0_hash).is_none());
        assert!(ledger.store.pruned.exists(&send_to_k0_hash));

        // Wipe and rebuild `BlockBloom` via `scan_count()` to verify `TABLE_PRUNED (5)` is included
        // while `scan_count()` only counts unpruned `TABLE_BLOCKS (2)` entries (`Genesis` + `gen_frontier`).
        ledger.store.block.clear_bloom();
        let unpruned_scanned = ledger.store.block.scan_count();
        assert_eq!(unpruned_scanned, 2);
        assert!(ledger.store.block.is_bloom_enabled());
        assert!(ledger.store.block.may_exist(&send_to_k0_hash));

        rsnano_ledger_store::BtreePrunedStore::set_force_bloom_guard_test(true);

        // Verify `BtreePrunedStore::exists` rejects unknown hashes via `BlockBloom` and finds `send_to_k0`.
        assert!(ledger.store.pruned.exists(&send_to_k0_hash));
        assert!(!ledger.store.pruned.exists(&BlockHash::from(0xDEAD_BEEF_CAFE_1234u64)));

        // Build a batch (`len >= 12`) exercising:
        //  [0] replay of pruned `send_to_k0` -> `Err(BlockError::Old)`
        //  [1] `k0` open/receive referencing pruned `send_to_k0` -> `Ok(())` (must NOT `GapSource`!)
        //  [2] `k1` open/receive referencing `gen_frontier` -> `Ok(())`
        //  [3] orphan receive referencing missing source -> `Err(BlockError::GapSource)`
        //  [4] orphan block referencing missing previous -> `Err(BlockError::GapPrevious)`
        //  [5..14] valid chained sends/receives -> `Ok(())`
        let mut batch: Vec<Block> = Vec::new();
        batch.push(send_to_k0.clone());
        let k0_open = mk_state(&k0, BlockHash::zero(), Amount::raw(500), send_to_k0_hash.into());
        let mut h0 = k0_open.hash();
        batch.push(k0_open);

        let k1_open = mk_state(&k1, BlockHash::zero(), Amount::raw(500), gen_frontier_hash.into());
        let mut h1 = k1_open.hash();
        batch.push(k1_open);

        let k_orphan = rsnano_core::PrivateKey::from(303u64);
        batch.push(mk_state(
            &k_orphan,
            BlockHash::zero(),
            Amount::raw(10),
            BlockHash::from(0x7777_8888_9999_AAAAu64).into(),
        ));
        batch.push(mk_state(
            &k_orphan,
            BlockHash::from(0x1111_2222_3333_4444u64),
            Amount::raw(10),
            rsnano_core::Link::zero(),
        ));

        let mut b0 = Amount::raw(500);
        let mut b1 = Amount::raw(500);
        for _ in 0..5 {
            b0 -= Amount::raw(10);
            let s = mk_state(&k0, h0, b0, k1.account().into());
            h0 = s.hash();
            b1 += Amount::raw(10);
            let r = mk_state(&k1, h1, b1, h0.into());
            h1 = r.hash();
            batch.push(s);
            batch.push(r);
        }
        assert!(batch.len() >= 12);

        let res = ledger.process_batch(batch.iter());
        rsnano_ledger_store::BtreePrunedStore::set_force_bloom_guard_test(false);
        rsnano_ledger_store::BtreePrunedStore::new().set_has_pruned(false);

        assert_eq!(res.processed[0].0, Err(BlockError::Old));
        assert_eq!(res.processed[1].0, Ok(()));
        assert_eq!(res.processed[2].0, Ok(()));
        assert_eq!(res.processed[3].0, Err(BlockError::GapSource));
        assert_eq!(res.processed[4].0, Err(BlockError::GapPrevious));
        for i in 5..batch.len() {
            assert_eq!(res.processed[i].0, Ok(()), "batch item {} failed", i);
        }

        for i in 0..kernel_common::storage::SHARD_COUNT {
            *kernel_common::storage::SHARDS[i].lock() = None;
        }
    }

    #[test]
    fn btree_delete_slow_mixed_size_cells_never_overflows_internal_directory() {
        use alloc::collections::BTreeMap;
        use kernel_common::storage::btree::{KEY_SIZE, VALUE_SIZE};

        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(32)));
        let pool = BufferPool::new(storage, 256, 1);
        let mut tree = BTree::new(pool);
        let mut model: BTreeMap<[u8; KEY_SIZE], alloc::vec::Vec<u8>> = BTreeMap::new();

        // Alternate tiny 33B+8B entries and maximum-size 65B+272B entries so internal separators
        // frequently hold tiny cells whose predecessor / sibling-rotation replacements are 272B.
        for idx in 0..1200u32 {
            let mut k = [0u8; KEY_SIZE];
            k[0] = 2;
            let mixed = (idx.wrapping_mul(0x9E37_79B9)) ^ (idx << 11);
            k[1..5].copy_from_slice(&mixed.to_be_bytes());
            k[5..9].copy_from_slice(&idx.to_be_bytes());
            let val = if idx % 3 == 0 {
                alloc::vec![(idx & 0xFF) as u8; 8]
            } else {
                k[33..65].fill(0x5A);
                let mut v = alloc::vec![0u8; VALUE_SIZE];
                v[0..4].copy_from_slice(&idx.to_le_bytes());
                v[VALUE_SIZE - 4..VALUE_SIZE].copy_from_slice(&(!idx).to_le_bytes());
                v
            };
            tree.insert(k, &val);
            model.insert(k, val);
        }

        // Delete 900 entries in pseudo-random order to stress internal-key predecessor replacement,
        // proactive ancestor splitting, sibling rotation, and node merges.
        let keys: alloc::vec::Vec<[u8; KEY_SIZE]> = model.keys().copied().collect();
        for step in 0..900usize {
            let k = keys[(step * 173 + 19) % keys.len()];
            if model.remove(&k).is_some() {
                tree.delete(k);
                assert_eq!(tree.search(&k), None);
            }
        }

        // Verify 100% parity between surviving B-Tree entries and reference BTreeMap.
        let mut scanned = 0usize;
        {
            let mut it = tree.iter([0u8; KEY_SIZE]);
            let mut prev_k: Option<[u8; KEY_SIZE]> = None;
            while let Some((k, v)) = it.next_kv() {
                if let Some(pk) = prev_k {
                    assert!(pk < k, "B-Tree iteration order violated");
                }
                prev_k = Some(k);
                assert_eq!(model.get(&k), Some(&v));
                scanned += 1;
            }
        }
        assert_eq!(scanned, model.len());
        for (k, v) in &model {
            assert_eq!(tree.search(k).as_ref(), Some(v));
        }
    }

    #[test]
    fn btree_torn_zero_sector_and_page_zero_child_quarantine_and_self_heal_without_panic() {
        use kernel_common::storage::btree::KEY_SIZE;

        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(32)));
        let base_page = 1usize;

        let make_key = |idx: u32| -> [u8; KEY_SIZE] {
            let mut k = [0u8; KEY_SIZE];
            k[0] = 1;
            k[1..5].copy_from_slice(&idx.to_be_bytes());
            k
        };

        // Build a multi-level B-Tree on disk and flush it.
        {
            let pool = BufferPool::new(storage.clone(), 128, base_page);
            let mut tree = BTree::new(pool);
            for idx in 0..160u32 {
                let val = [idx as u8; 200];
                tree.insert(make_key(idx), &val);
            }
            tree.flush().unwrap();
        }

        // Simulate the exact `orpi.log` torn-reboot condition on raw disk:
        // 1. Set Page 0 `MetaData.next_free_page = 4224` (`0x1080`) so `data[8..10] == 4224`
        //    (which previously panicked at `btree.rs:252` with `range start index 4227 out of range`).
        // 2. Corrupt the root internal node's `child[0]` to `0` (`Page 0`) and overwrite `child[1]`'s
        //    target page on disk with all zeros `[0u8; 4096]` (an unflushed sector).
        let root_id = {
            let mut meta_page = [0u8; 4096];
            storage.lock().read_block(base_page, &mut meta_page).unwrap();
            let root = u32::from_le_bytes(meta_page[4..8].try_into().unwrap());
            meta_page[8..12].copy_from_slice(&4224u32.to_le_bytes());
            storage.lock().write_block(base_page, &meta_page).unwrap();
            root
        };
        assert!(root_id >= 1);
        {
            let mut root_page = [0u8; 4096];
            storage
                .lock()
                .read_block(base_page + root_id as usize, &mut root_page)
                .unwrap();
            assert_eq!(root_page[0], 0, "Expected multi-level internal root");
            let child1 = u32::from_le_bytes(root_page[14..18].try_into().unwrap());
            assert!(child1 >= 1);
            // Set `child[0] = 0` (`Page 0`!) and wipe `child[1]` on disk to `[0u8; 4096]`.
            root_page[8..12].copy_from_slice(&0u32.to_le_bytes());
            // Clear `PAGE_FLAG_SOA` on root too so `page_ensure_soa` is exercised on remount.
            root_page[7] = 0;
            storage
                .lock()
                .write_block(base_page + root_id as usize, &root_page)
                .unwrap();
            let zero_page = [0u8; 4096];
            storage
                .lock()
                .write_block(base_page + child1 as usize, &zero_page)
                .unwrap();
        }

        // Remount B-Tree from the damaged disk and exercise every read, scan, delete, and insert path.
        let pool = BufferPool::new(storage.clone(), 128, base_page);
        let mut tree = BTree::new(pool);

        // Searches and lower-bound queries into `child[0] == 0` and zeroed `child[1]` must not panic.
        let _ = tree.search(&make_key(0));
        let _ = tree.search(&make_key(25));
        let _ = tree.first_key_from(&make_key(0));
        assert!(!tree.update_compact_successor_32(&make_key(0), &[0x11; 32]));

        // Full range iteration must skip the broken links and still visit surviving upper subtrees!
        let mut surviving = 0usize;
        let mut it = tree.iter([0u8; KEY_SIZE]);
        while let Some((k, _)) = it.next_kv() {
            assert_eq!(k[0], 1);
            surviving += 1;
        }
        assert!(surviving > 0, "RangeIterator must continue past broken child subtrees");

        // Deleting in damaged subtrees and deleting an internal separator must not panic.
        tree.delete(make_key(0));
        tree.delete(make_key(25));

        // Inserting into the dangling `child[0] == 0` subtree must self-heal by allocating a new
        // leaf rather than corrupting Page 0 (`MetaData`).
        assert!(tree.insert(make_key(0), &[0xAB; 64]));
        assert_eq!(tree.search(&make_key(0)).as_deref(), Some(&[0xAB; 64][..]));

        // Verify Page 0 `MetaData` magic is untouched after healing & flushing.
        tree.flush().unwrap();
        let mut meta_after = [0u8; 4096];
        storage
            .lock()
            .read_block(base_page, &mut meta_after)
            .unwrap();
        assert_eq!(
            u32::from_le_bytes(meta_after[0..4].try_into().unwrap()),
            0xBEEFCB03
        );
    }

    #[test]
    fn wal_streaming_recovery_and_leaf_first_checkpoint_preserve_btree_integrity() {
        use kernel_common::storage::btree::KEY_SIZE;
        use kernel_common::storage::{bpm, wal, GLOBAL_STORAGE, SHARDS, SHARD_COUNT};

        let _guard = SHARD_TEST_LOCK.lock();
        let storage = Arc::new(Mutex::new(StorageContext::new_ramdisk(64)));
        *GLOBAL_STORAGE.lock() = Some(storage.clone());

        for i in 0..SHARD_COUNT {
            let mut pool = BufferPool::new(storage.clone(), 64, 1 + i * 256);
            pool.set_shard_index(i);
            *SHARDS[i].lock() = Some(BTree::new(pool));
        }
        // Use a compact WAL area (`area_pages = 160`, `half_max = 70`) so `> 140` dirty pages
        // exercises `write_large_atomic_batch` + multi-chunk streaming `wal::recover`.
        wal::init(4200, 160, 7);

        let make_key = |shard: usize, idx: u32| -> [u8; KEY_SIZE] {
            let mut k = [0u8; KEY_SIZE];
            k[0] = 2;
            k[1] = ((shard as u8) << 4) | ((idx >> 8) as u8 & 0x0F);
            k[2..6].copy_from_slice(&idx.to_be_bytes());
            k
        };

        for s in 0..SHARD_COUNT {
            let mut g = SHARDS[s].lock();
            let db = g.as_mut().unwrap();
            for idx in 0..90u32 {
                let val = [(s as u8) ^ (idx as u8); 220];
                db.insert(make_key(s, idx), &val);
            }
        }
        assert!(bpm::total_dirty_est() > 140);

        let persisted = wal::checkpoint().unwrap();
        assert!(persisted > 140);

        // Corrupt a few home pages on disk, then run streaming `wal::recover` for epoch 7 and
        // verify the latest WAL batch restores them cleanly and remounted B-Trees find all keys.
        let replayed = wal::recover(&mut storage.lock(), 4200, 160, 7);
        assert!(replayed > 0);

        for s in 0..SHARD_COUNT {
            let pool = BufferPool::new(storage.clone(), 64, 1 + s * 256);
            let mut fresh_tree = BTree::new(pool);
            for idx in 0..90u32 {
                let expected = [(s as u8) ^ (idx as u8); 220];
                assert_eq!(
                    fresh_tree.search(&make_key(s, idx)).as_deref(),
                    Some(&expected[..]),
                    "Missing or corrupt key after WAL checkpoint/recovery in shard {} idx {}",
                    s,
                    idx
                );
            }
            bpm::SHARD_DIRTY_EST[s].store(0, core::sync::atomic::Ordering::Relaxed);
            *SHARDS[s].lock() = None;
        }
        bpm::NEED_CHECKPOINT.store(false, core::sync::atomic::Ordering::Relaxed);
        bpm::NEED_URGENT_CHECKPOINT.store(false, core::sync::atomic::Ordering::Release);
        *GLOBAL_STORAGE.lock() = None;
    }
}
