use rsnano_core::{
    utils::{BufferReader, Deserialize, MutStreamAdapter, Serialize},
    Account, AccountInfo,
};

use kernel_common::storage::{SHARDS, get_shard_index, SHARD_COUNT};
use kernel_common::storage::btree::KEY_SIZE;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use crate::LedgerCache;

/// Maximum unconfirmed accounts tracked per shard in RAM (`64 * 1,024 = 65,536` accounts max, `< 2.5 MB`).
const MAX_UNCONFIRMED_PER_SHARD: usize = 1024;
/// Maximum recently confirmed accounts buffered for `on_up_to_date` observers (`BoundedBacklog`).
const MAX_RECENTLY_CONFIRMED: usize = 4096;

/// Sharded in-RAM index of accounts with `block_count > confirmation_height` (`Account -> block_count`).
/// Eliminates full-table `BacklogScan` sweeps across 35M cold accounts on NVMe.
static UNCONFIRMED_ACCOUNTS: [spin::Mutex<BTreeMap<Account, u64>>; SHARD_COUNT] =
    [const { spin::Mutex::new(BTreeMap::new()) }; SHARD_COUNT];
static UNCONFIRMED_COUNT: AtomicUsize = AtomicUsize::new(0);
static UNCONFIRMED_OVERFLOW: AtomicBool = AtomicBool::new(false);

static RECENTLY_CONFIRMED: spin::Mutex<Vec<Account>> = spin::Mutex::new(Vec::new());
static RECENTLY_CONFIRMED_LEN: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn account_shard(account: &Account) -> usize {
    (account.as_bytes()[0] >> 2) as usize
}

#[inline]
fn push_recently_confirmed(account: Account) {
    let mut guard = RECENTLY_CONFIRMED.lock();
    if guard.len() < MAX_RECENTLY_CONFIRMED {
        guard.push(account);
        RECENTLY_CONFIRMED_LEN.store(guard.len(), Ordering::Relaxed);
    }
}

/// Records that `account` was written with `block_count` in `TABLE_ACCOUNTS`.
#[inline]
pub fn unconfirmed_account_on_account_put(account: &Account, block_count: u64) {
    if block_count == 0 {
        return;
    }
    if !cfg!(test) {
        if let Some(conf) = crate::confirmation_height_store::hot_conf_height_get(account) {
            if conf.height >= block_count {
                let shard = account_shard(account);
                let mut map = UNCONFIRMED_ACCOUNTS[shard].lock();
                if map.remove(account).is_some() {
                    UNCONFIRMED_COUNT.fetch_sub(1, Ordering::Relaxed);
                }
                return;
            }
        }
    }
    let shard = account_shard(account);
    let mut map = UNCONFIRMED_ACCOUNTS[shard].lock();
    if let Some(existing) = map.get_mut(account) {
        *existing = block_count;
    } else if map.len() < MAX_UNCONFIRMED_PER_SHARD {
        map.insert(*account, block_count);
        UNCONFIRMED_COUNT.fetch_add(1, Ordering::Relaxed);
    } else {
        UNCONFIRMED_OVERFLOW.store(true, Ordering::Release);
    }
}

/// Records that `account` was deleted from `TABLE_ACCOUNTS`.
#[inline]
pub fn unconfirmed_account_on_account_del(account: &Account) {
    let shard = account_shard(account);
    let mut map = UNCONFIRMED_ACCOUNTS[shard].lock();
    if map.remove(account).is_some() {
        UNCONFIRMED_COUNT.fetch_sub(1, Ordering::Relaxed);
        drop(map);
        push_recently_confirmed(*account);
    }
}

/// Records that `account`'s confirmation height advanced to `conf_height`.
/// If `conf_height >= tracked_block_count`, removes `account` in $O(\log U)$ from the shard map.
#[inline]
pub fn unconfirmed_account_on_conf_put(account: &Account, conf_height: u64) {
    let shard = account_shard(account);
    let mut map = UNCONFIRMED_ACCOUNTS[shard].lock();
    if let Some(&block_count) = map.get(account) {
        if conf_height >= block_count {
            map.remove(account);
            UNCONFIRMED_COUNT.fetch_sub(1, Ordering::Relaxed);
            drop(map);
            push_recently_confirmed(*account);
        }
    }
}

/// Records that `account`'s confirmation height entry was deleted.
#[inline]
pub fn unconfirmed_account_on_conf_del(account: &Account) {
    if let Some(info) = hot_account_get(account) {
        if info.block_count > 0 {
            unconfirmed_account_on_account_put(account, info.block_count);
        }
    }
}

/// Seeds an unconfirmed account discovered during the boot-time `LedgerRecount` merge-join.
#[inline]
pub fn unconfirmed_account_seed(account: &Account, block_count: u64) {
    unconfirmed_account_on_account_put(account, block_count);
}

/// Removes `account` from `UNCONFIRMED_ACCOUNTS` if `BacklogScan` verified on disk that
/// `current_conf_height >= current_block_count` (or the account no longer exists).
#[inline]
pub fn unconfirmed_account_resolve_clean(account: &Account, current_conf_height: u64) {
    let shard = account_shard(account);
    let mut map = UNCONFIRMED_ACCOUNTS[shard].lock();
    if let Some(&tracked_bc) = map.get(account) {
        if current_conf_height == u64::MAX || current_conf_height >= tracked_bc {
            map.remove(account);
            UNCONFIRMED_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Clears all tracked unconfirmed and recently confirmed accounts (used on DB wipe / test reset).
pub fn unconfirmed_accounts_clear() {
    for s in 0..SHARD_COUNT {
        UNCONFIRMED_ACCOUNTS[s].lock().clear();
    }
    UNCONFIRMED_COUNT.store(0, Ordering::Relaxed);
    UNCONFIRMED_OVERFLOW.store(false, Ordering::Release);
    RECENTLY_CONFIRMED.lock().clear();
    RECENTLY_CONFIRMED_LEN.store(0, Ordering::Relaxed);
}

/// Returns `true` if `UNCONFIRMED_ACCOUNTS` dropped at least one unconfirmed account
/// due to hitting `MAX_UNCONFIRMED_PER_SHARD`, requiring a paced NVMe `TABLE_ACCOUNTS` fallback sweep.
#[inline(always)]
pub fn unconfirmed_accounts_overflowed() -> bool {
    UNCONFIRMED_OVERFLOW.load(Ordering::Acquire)
}

/// Clears the overflow flag once a full NVMe `TABLE_ACCOUNTS` sweep confirms no unconfirmed
/// accounts remain outside `UNCONFIRMED_ACCOUNTS`.
#[inline(always)]
pub fn unconfirmed_accounts_clear_overflow() {
    UNCONFIRMED_OVERFLOW.store(false, Ordering::Release);
}

/// Lock-free $O(1)$ count of tracked unconfirmed accounts.
#[inline(always)]
pub fn unconfirmed_accounts_count() -> usize {
    UNCONFIRMED_COUNT.load(Ordering::Relaxed)
}

/// Lock-free $O(1)$ check whether `BacklogScan` has any unconfirmed or newly cemented accounts to process.
#[inline(always)]
pub fn unconfirmed_accounts_has_work() -> bool {
    UNCONFIRMED_COUNT.load(Ordering::Relaxed) > 0
        || RECENTLY_CONFIRMED_LEN.load(Ordering::Relaxed) > 0
}

/// Drains up to `max_count` recently cemented accounts for `on_up_to_date` notifications.
pub fn drain_recently_confirmed(max_count: usize) -> Vec<Account> {
    if RECENTLY_CONFIRMED_LEN.load(Ordering::Relaxed) == 0 {
        return Vec::new();
    }
    let mut guard = RECENTLY_CONFIRMED.lock();
    let take = guard.len().min(max_count);
    let out: Vec<Account> = guard.drain(..take).collect();
    RECENTLY_CONFIRMED_LEN.store(guard.len(), Ordering::Relaxed);
    out
}

/// Fetches up to `max_count` tracked unconfirmed accounts starting at `>= start` across the 64 in-RAM shard maps.
/// Returns `(accounts, last_account, reached_end)`.
pub fn unconfirmed_accounts_next_batch(
    start: Account,
    max_count: usize,
) -> (Vec<Account>, Option<Account>, bool) {
    let mut out = Vec::new();
    if UNCONFIRMED_COUNT.load(Ordering::Relaxed) == 0 || max_count == 0 {
        return (out, None, true);
    }
    let start_shard = account_shard(&start);
    let mut reached_end = true;
    for s in start_shard..SHARD_COUNT {
        let map = UNCONFIRMED_ACCOUNTS[s].lock();
        if map.is_empty() {
            continue;
        }
        let iter = if s == start_shard {
            map.range(start..)
        } else {
            map.range(Account::zero()..)
        };
        for (&acc, _) in iter {
            out.push(acc);
            if out.len() >= max_count {
                reached_end = false;
                break;
            }
        }
        if !reached_end {
            break;
        }
    }
    let last = out.last().copied();
    (out, last, reached_end)
}

const ACCOUNT_BLOOM_BUCKETS: usize = 1 << 13; // 8,192 4-word buckets = 32,768 u64s = 256 KB
const ACCOUNT_BLOOM_WORDS: usize = ACCOUNT_BLOOM_BUCKETS * 4;
const ACCOUNT_BLOOM_MAX_ACCOUNTS: u64 = 250_000;

static ACCOUNT_BLOOM: [AtomicU64; ACCOUNT_BLOOM_WORDS] =
    [const { AtomicU64::new(0) }; ACCOUNT_BLOOM_WORDS];
static ACCOUNT_BLOOM_READY: AtomicBool = AtomicBool::new(false);

#[inline]
fn account_bloom_probes(bytes: &[u8; 32]) -> (usize, u64, u64, u64, u64) {
    let w0 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let w1 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let base = ((w0 as usize) & (ACCOUNT_BLOOM_BUCKETS - 1)) * 4;
    let m0 = (1u64 << (w1 & 63)) | (1u64 << ((w1 >> 6) & 63));
    let m1 = (1u64 << ((w1 >> 12) & 63)) | (1u64 << ((w1 >> 18) & 63));
    let m2 = 1u64 << ((w1 >> 24) & 63);
    let m3 = 1u64 << ((w1 >> 30) & 63);
    (base, m0, m1, m2, m3)
}

#[inline]
fn account_bloom_insert(bytes: &[u8; 32]) {
    let (base, m0, m1, m2, m3) = account_bloom_probes(bytes);
    ACCOUNT_BLOOM[base].fetch_or(m0, Ordering::Relaxed);
    ACCOUNT_BLOOM[base + 1].fetch_or(m1, Ordering::Relaxed);
    ACCOUNT_BLOOM[base + 2].fetch_or(m2, Ordering::Relaxed);
    ACCOUNT_BLOOM[base + 3].fetch_or(m3, Ordering::Relaxed);
}

#[inline]
fn account_bloom_may_contain(bytes: &[u8; 32]) -> bool {
    let (base, m0, m1, m2, m3) = account_bloom_probes(bytes);
    (ACCOUNT_BLOOM[base].load(Ordering::Relaxed) & m0 == m0)
        && (ACCOUNT_BLOOM[base + 1].load(Ordering::Relaxed) & m1 == m1)
        && (ACCOUNT_BLOOM[base + 2].load(Ordering::Relaxed) & m2 == m2)
        && (ACCOUNT_BLOOM[base + 3].load(Ordering::Relaxed) & m3 == m3)
}

const HOT_ACCOUNT_WAYS: usize = 8;
const HOT_ACCOUNT_SETS: usize = 16; // 64 shards * 16 sets * 8 ways = 8,192 hot accounts (8-way in .bss)

const _: () = assert!(!core::mem::needs_drop::<AccountInfo>());

#[repr(C, align(64))]
struct HotAccountSet {
    gens: [u32; HOT_ACCOUNT_WAYS],
    tags: [u32; HOT_ACCOUNT_WAYS],
    accounts: [Account; HOT_ACCOUNT_WAYS],
    infos: [core::mem::MaybeUninit<AccountInfo>; HOT_ACCOUNT_WAYS],
}

impl HotAccountSet {
    const EMPTY: Self = Self {
        gens: [0; HOT_ACCOUNT_WAYS],
        tags: [0; HOT_ACCOUNT_WAYS],
        accounts: [Account::zero(); HOT_ACCOUNT_WAYS],
        infos: [const { core::mem::MaybeUninit::zeroed() }; HOT_ACCOUNT_WAYS],
    };
}

static HOT_ACCOUNTS: [spin::Mutex<[HotAccountSet; HOT_ACCOUNT_SETS]>; SHARD_COUNT] =
    [const { spin::Mutex::new([const { HotAccountSet::EMPTY }; HOT_ACCOUNT_SETS]) }; SHARD_COUNT];

#[inline]
fn hot_account_set(account: &Account) -> (usize, usize, usize, u32) {
    let b = account.as_bytes();
    let shard = (b[0] >> 2) as usize;
    let w = u32::from_ne_bytes([b[1], b[2], b[3], b[4]])
        ^ u32::from_ne_bytes([b[5], b[6], b[7], b[8]]).rotate_left(13);
    let h = w.wrapping_mul(0x9E37_79B9);
    let set_idx = (h >> 28) as usize & (HOT_ACCOUNT_SETS - 1);
    let victim_way = ((h >> 25) as usize) & (HOT_ACCOUNT_WAYS - 1);
    (shard, set_idx, victim_way, h)
}

#[inline]
fn hot_account_prefetch(account: &Account) {
    let (shard, set_idx, _, _) = hot_account_set(account);
    // SAFETY: `set_idx < HOT_ACCOUNT_SETS`; `prefetch_read` issues a non-faulting Zicbop
    // `prefetch.r` cache hint for the 64-byte `(gens, tags)` header of `HotAccountSet[set_idx]`.
    let ptr = unsafe {
        (&HOT_ACCOUNTS[shard] as *const _ as *const HotAccountSet).add(set_idx) as *const u8
    };
    kernel_common::storage::prefetch_read(ptr);
}

#[inline]
fn hot_account_get(account: &Account) -> Option<AccountInfo> {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, set_idx, _, tag) = hot_account_set(account);
    let guard = HOT_ACCOUNTS[shard].lock();
    let set = &guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_gen_tag(&set.gens, &set.tags, gen, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.accounts[way] == *account {
            // SAFETY: `set.infos[way]` was initialized with a valid `AccountInfo` before `set.gens[way]` was set to `gen > 0`.
            return Some(unsafe { set.infos[way].assume_init_ref().clone() });
        }
        mask &= mask - 1;
    }
    None
}

#[inline]
fn hot_account_exists(account: &Account) -> bool {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, set_idx, _, tag) = hot_account_set(account);
    let guard = HOT_ACCOUNTS[shard].lock();
    let set = &guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_gen_tag(&set.gens, &set.tags, gen, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.accounts[way] == *account {
            return true;
        }
        mask &= mask - 1;
    }
    false
}

#[inline]
fn hot_account_put_in_shard(
    guard: &mut [HotAccountSet; HOT_ACCOUNT_SETS],
    gen: u32,
    account: &Account,
    info: &AccountInfo,
) {
    let (_, set_idx, victim_way, tag) = hot_account_set(account);
    let set = &mut guard[set_idx];
    let (mut hit_mask, free_mask) =
        kernel_common::storage::match_8way_gen_tag_and_free(&set.gens, &set.tags, gen, tag);
    let mut target_way = if free_mask != 0 {
        free_mask.trailing_zeros() as usize
    } else {
        victim_way
    };
    while hit_mask != 0 {
        let way = hit_mask.trailing_zeros() as usize;
        if set.accounts[way] == *account {
            target_way = way;
            break;
        }
        hit_mask &= hit_mask - 1;
    }
    set.gens[target_way] = gen;
    set.tags[target_way] = tag;
    set.accounts[target_way] = *account;
    set.infos[target_way] = core::mem::MaybeUninit::new(info.clone());
}

#[inline]
fn hot_account_del_in_shard(
    guard: &mut [HotAccountSet; HOT_ACCOUNT_SETS],
    account: &Account,
) {
    let (_, set_idx, _, tag) = hot_account_set(account);
    let set = &mut guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_tag(&set.tags, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.accounts[way] == *account {
            set.gens[way] = 0;
        }
        mask &= mask - 1;
    }
}

#[inline]
fn hot_account_put(account: &Account, info: &AccountInfo) {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, _, _, _) = hot_account_set(account);
    let mut guard = HOT_ACCOUNTS[shard].lock();
    hot_account_put_in_shard(&mut guard, gen, account, info);
}

#[inline]
fn hot_account_del(account: &Account) {
    let (shard, _, _, _) = hot_account_set(account);
    let mut guard = HOT_ACCOUNTS[shard].lock();
    hot_account_del_in_shard(&mut guard, account);
}

pub struct BtreeAccountStore {
    #[allow(dead_code)]
    cache: Arc<LedgerCache>,
}

impl BtreeAccountStore {
    pub const TABLE_ID: u8 = 1;

    pub fn new(cache: Arc<LedgerCache>) -> Self {
        Self { cache }
    }

    fn make_key(&self, account: &Account) -> [u8; KEY_SIZE] {
        let mut key = [0u8; KEY_SIZE];
        key[0] = Self::TABLE_ID;
        key[1..33].copy_from_slice(account.as_bytes());
        key
    }

    pub fn put(&self, account: &Account, info: &AccountInfo) {
        account_bloom_insert(account.as_bytes());
        let key = self.make_key(account);
        let mut buffer = [0u8; 160];
        let mut adapter = MutStreamAdapter::new(&mut buffer);
        info.serialize(&mut adapter);
        let len = adapter.bytes_written();
        
        let shard_idx = get_shard_index(&key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            db.insert(key, &buffer[0..len]);
            drop(lock);
            if !cfg!(test) {
                hot_account_put(account, info);
            }
            unconfirmed_account_on_account_put(account, info.block_count);
        }
    }

    /// Applies a key-sorted slice of `(Account, (AccountInfo /* first_old */, AccountInfo /* target */))`,
    /// acquiring each shard B-Tree lock, `HOT_ACCOUNTS` shard lock, and `UNCONFIRMED_ACCOUNTS` shard lock
    /// at most once per shard.
    pub fn flush_batch(&self, items: &[(Account, (AccountInfo, AccountInfo))]) {
        if items.is_empty() {
            return;
        }
        let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
        let mut key = [0u8; KEY_SIZE];
        key[0] = Self::TABLE_ID;
        let mut buffer = [0u8; 160];
        let mut i = 0;
        let n = items.len();
        while i < n {
            let shard_idx = (items[i].0.as_bytes()[0] >> 2) as usize;
            let mut j = i + 1;
            while j < n && ((items[j].0.as_bytes()[0] >> 2) as usize) == shard_idx {
                j += 1;
            }
            let shard_items = &items[i..j];
            let mut has_db = false;
            let mut deleted_accounts = 0u64;
            {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(db) = lock.as_mut() {
                    has_db = true;
                    db.prefetch_keys_iter(shard_items.len(), |idx| {
                        let mut k = [0u8; KEY_SIZE];
                        k[0] = Self::TABLE_ID;
                        k[1..33].copy_from_slice(shard_items[idx].0.as_bytes());
                        k
                    });
                    for (account, (first_old_info, target_info)) in shard_items {
                        key[1..33].copy_from_slice(account.as_bytes());
                        if !target_info.head.is_zero() {
                            if !first_old_info.head.is_zero()
                                && first_old_info.epoch != target_info.epoch
                            {
                                db.delete(key);
                            }
                            let mut adapter = MutStreamAdapter::new(&mut buffer);
                            target_info.serialize(&mut adapter);
                            let len = adapter.bytes_written();
                            db.insert(key, &buffer[0..len]);
                        } else {
                            db.delete(key);
                            deleted_accounts += 1;
                        }
                    }
                }
            }
            if deleted_accounts > 0 {
                self.cache
                    .account_count
                    .fetch_sub(deleted_accounts, Ordering::SeqCst);
            }
            if has_db {
                for (account, (_, target_info)) in shard_items {
                    if !target_info.head.is_zero() {
                        account_bloom_insert(account.as_bytes());
                    }
                }
                if !cfg!(test) {
                    let mut hot_guard = HOT_ACCOUNTS[shard_idx].lock();
                    for (account, (_, target_info)) in shard_items {
                        if !target_info.head.is_zero() {
                            hot_account_put_in_shard(&mut hot_guard, gen, account, target_info);
                        } else {
                            hot_account_del_in_shard(&mut hot_guard, account);
                        }
                    }
                }
                let mut unconf_map = UNCONFIRMED_ACCOUNTS[shard_idx].lock();
                let mut added_unconf = 0usize;
                let mut sub_unconf = 0usize;
                for (account, (_, target_info)) in shard_items {
                    if !target_info.head.is_zero() && target_info.block_count > 0 {
                        let is_confirmed = !cfg!(test)
                            && crate::confirmation_height_store::hot_conf_height_get(account)
                                .is_some_and(|c| c.height >= target_info.block_count);
                        if is_confirmed {
                            if unconf_map.remove(account).is_some() {
                                sub_unconf += 1;
                            }
                        } else if let Some(existing) = unconf_map.get_mut(account) {
                            *existing = target_info.block_count;
                        } else if unconf_map.len() < MAX_UNCONFIRMED_PER_SHARD {
                            unconf_map.insert(*account, target_info.block_count);
                            added_unconf += 1;
                        } else {
                            UNCONFIRMED_OVERFLOW.store(true, Ordering::Release);
                        }
                    } else if unconf_map.remove(account).is_some() {
                        sub_unconf += 1;
                    }
                }
                drop(unconf_map);
                if added_unconf > sub_unconf {
                    UNCONFIRMED_COUNT.fetch_add(added_unconf - sub_unconf, Ordering::Relaxed);
                } else if sub_unconf > added_unconf {
                    UNCONFIRMED_COUNT.fetch_sub(sub_unconf - added_unconf, Ordering::Relaxed);
                }
            }
            i = j;
        }
    }

    #[inline]
    pub fn prefetch_hot(&self, account: &Account) {
        if !cfg!(test) {
            hot_account_prefetch(account);
        }
    }

    #[inline]
    pub fn get_hot(&self, account: &Account) -> Option<AccountInfo> {
        if !cfg!(test) {
            if ACCOUNT_BLOOM_READY.load(Ordering::Acquire)
                && !account_bloom_may_contain(account.as_bytes())
            {
                return None;
            }
            hot_account_get(account)
        } else {
            None
        }
    }

    /// Resolves `account` in RAM with at most one spinlock acquisition:
    /// - `Some(None)` if `ACCOUNT_BLOOM` proves the account does not exist on disk (zero locks),
    /// - `Some(Some(info))` if cached in `HOT_ACCOUNTS` (one lock),
    /// - `None` on a cold B-Tree miss that requires a disk/B-Tree prefetch.
    #[inline]
    pub fn probe_hot(&self, account: &Account) -> Option<Option<AccountInfo>> {
        if cfg!(test) {
            return None;
        }
        if ACCOUNT_BLOOM_READY.load(Ordering::Acquire)
            && !account_bloom_may_contain(account.as_bytes())
        {
            return Some(None);
        }
        hot_account_get(account).map(Some)
    }

    /// Returns `true` if `account` can be resolved immediately in RAM without a B-Tree read
    /// (either confirmed absent by `ACCOUNT_BLOOM` or cached in `HOT_ACCOUNTS`).
    #[inline]
    pub fn is_hot_or_absent(&self, account: &Account) -> bool {
        if cfg!(test) {
            return false;
        }
        if ACCOUNT_BLOOM_READY.load(Ordering::Acquire)
            && !account_bloom_may_contain(account.as_bytes())
        {
            return true;
        }
        hot_account_exists(account)
    }

    /// Batch-prefetches non-resident B-Tree leaf pages for a sorted slice of `Account`s across
    /// K3's 64 shards (`>> 2`), skipping accounts filtered by `ACCOUNT_BLOOM` or cached in `HOT_ACCOUNTS`.
    pub fn prefetch_sorted_accounts(&self, sorted_accounts: &[Account]) {
        if sorted_accounts.len() <= 1 {
            return;
        }
        let bloom_ready = !cfg!(test) && ACCOUNT_BLOOM_READY.load(Ordering::Acquire);
        let mut i = 0;
        let n = sorted_accounts.len();
        while i < n {
            let shard_idx = (sorted_accounts[i].as_bytes()[0] >> 2) as usize;
            let mut j = i + 1;
            while j < n && ((sorted_accounts[j].as_bytes()[0] >> 2) as usize) == shard_idx {
                j += 1;
            }
            let slice = &sorted_accounts[i..j];
            if slice.len() > 1 {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(db) = lock.as_mut() {
                    db.prefetch_keys_iter(slice.len(), |idx| {
                        let acc = &slice[idx];
                        if (bloom_ready && !account_bloom_may_contain(acc.as_bytes()))
                            || (!cfg!(test) && hot_account_exists(acc))
                        {
                            return [0u8; KEY_SIZE];
                        }
                        let mut k = [0u8; KEY_SIZE];
                        k[0] = Self::TABLE_ID;
                        k[1..33].copy_from_slice(acc.as_bytes());
                        k
                    });
                }
            }
            i = j;
        }
    }

    pub fn get(&self, account: &Account) -> Option<AccountInfo> {
        if !cfg!(test)
            && ACCOUNT_BLOOM_READY.load(Ordering::Acquire)
            && !account_bloom_may_contain(account.as_bytes())
        {
            return None;
        }
        if !cfg!(test) {
            if let Some(cached) = hot_account_get(account) {
                return Some(cached);
            }
        }
        let key = self.make_key(account);
        let shard_idx = get_shard_index(&key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            if let Some(Some(info)) = db.get_with(&key, |value| {
                let mut stream = BufferReader::new(value);
                AccountInfo::deserialize(&mut stream).ok()
            }) {
                drop(lock);
                if !cfg!(test) {
                    hot_account_put(account, &info);
                }
                tracing::debug!("AccountStore: found account {}, head={}", account.encode_account(), info.head);
                return Some(info);
            }
        }
        // tracing::debug!("AccountStore: NOT found account {}", account.encode_account());
        None
    }

    pub fn clear_bloom(&self) {
        kernel_common::storage::STORAGE_GEN.fetch_add(1, Ordering::Release);
        unconfirmed_accounts_clear();
        ACCOUNT_BLOOM_READY.store(false, Ordering::Release);
        for w in ACCOUNT_BLOOM.iter() {
            w.store(0, Ordering::Relaxed);
        }
    }

    pub fn disable_bloom(&self) {
        ACCOUNT_BLOOM_READY.store(false, Ordering::Release);
    }

    pub fn populate_bloom(&self) {
        self.clear_bloom();
        let mut account_count = 0u64;
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;

        for i in 0..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let mut it = db.iter(start_key);
                while let Some(step) = it.next_kv_with(|key, _value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let acc_bytes: [u8; 32] = key[1..33].try_into().unwrap();
                    account_bloom_insert(&acc_bytes);
                    Ok(())
                }) {
                    match step {
                        Ok(()) => {
                            account_count += 1;
                            if account_count > ACCOUNT_BLOOM_MAX_ACCOUNTS {
                                return;
                            }
                            if account_count % 2000 == 0 {
                                kernel_common::watchdog::kick();
                            }
                        }
                        Err(()) => break,
                    }
                }
            }
        }
        ACCOUNT_BLOOM_READY.store(true, Ordering::Release);
    }

    pub fn del(&self, account: &Account) {
        hot_account_del(account);
        let key = self.make_key(account);
        let shard_idx = get_shard_index(&key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            db.delete(key);
            drop(lock);
            unconfirmed_account_on_account_del(account);
        }
    }

    pub fn scan_count(&self) -> usize {
        let mut count = 0;
        for i in 0..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                count += db.count_prefixed(Self::TABLE_ID);
            }
        }
        count
    }

    /// Single-pass scan over the accounts table (matching RSNano `Ledger::initialize`),
    /// returning `(account_count, total_block_count)` without scanning the blocks table.
    pub fn scan_counts(&self) -> (u64, u64) {
        self.clear_bloom();
        let mut account_count = 0u64;
        let mut block_count = 0u64;
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;

        for i in 0..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let mut it = db.iter(start_key);
                while let Some(step) = it.next_kv_with(|key, value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let acc_bytes: [u8; 32] = key[1..33].try_into().unwrap();
                    account_bloom_insert(&acc_bytes);
                    let mut stream = BufferReader::new(value);
                    Ok(AccountInfo::deserialize(&mut stream)
                        .ok()
                        .map(|info| info.block_count))
                }) {
                    match step {
                        Ok(Some(bc)) => {
                            account_count += 1;
                            block_count += bc;
                            if account_count % 1000 == 0 {
                                kernel_common::watchdog::kick();
                            }
                        }
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
        if account_count <= ACCOUNT_BLOOM_MAX_ACCOUNTS {
            ACCOUNT_BLOOM_READY.store(true, Ordering::Release);
        }
        (account_count, block_count)
    }

    pub fn count(&self) -> usize {
        self.cache.account_count.load(core::sync::atomic::Ordering::Relaxed) as usize
    }

    pub fn for_each_while<F>(&self, start: Account, mut f: F)
    where
        F: FnMut(Account, AccountInfo) -> bool,
    {
        let start_key = self.make_key(&start);
        let start_shard = get_shard_index(&start_key);

        for i in start_shard..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let seek_key = if i == start_shard {
                    start_key
                } else {
                    let mut k = [0u8; KEY_SIZE];
                    k[0] = Self::TABLE_ID;
                    k[1] = (i as u8) << 2;
                    k
                };
                let mut it = db.iter(seek_key);
                while let Some(step) = it.next_kv_with(|key, value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let account = Account::from_bytes(key[1..33].try_into().unwrap());
                    let mut stream = BufferReader::new(value);
                    Ok(AccountInfo::deserialize(&mut stream).ok().map(|info| (account, info)))
                }) {
                    match step {
                        Ok(Some((account, info))) => {
                            if !f(account, info) {
                                return;
                            }
                        }
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
    }

    pub fn for_each<F>(&self, start: Account, mut f: F)
    where
        F: FnMut(Account, AccountInfo),
    {
        let start_key = self.make_key(&start);
        let start_shard = get_shard_index(&start_key);

        for i in start_shard..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let seek_key = if i == start_shard {
                    start_key
                } else {
                    let mut k = [0u8; KEY_SIZE];
                    k[0] = Self::TABLE_ID;
                    k[1] = (i as u8) << 2;
                    k
                };
                let mut it = db.iter(seek_key);
                while let Some(step) = it.next_kv_with(|key, value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let account = Account::from_bytes(key[1..33].try_into().unwrap());
                    let mut stream = BufferReader::new(value);
                    Ok(AccountInfo::deserialize(&mut stream).ok().map(|info| (account, info)))
                }) {
                    match step {
                        Ok(Some((account, info))) => f(account, info),
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
    }

    /// Scan-eviction-protected batch read of up to `max_count` accounts starting at `>= start`.
    /// Releases each shard B-Tree lock before returning so callers can safely query other tables.
    /// Returns `(accounts, last_account, reached_end)`.
    pub fn scan_batch(
        &self,
        start: Account,
        max_count: usize,
    ) -> (Vec<(Account, AccountInfo)>, Option<Account>, bool) {
        if max_count == 0 {
            return (Vec::new(), None, false);
        }
        let mut out = Vec::with_capacity(max_count.min(256));
        let mut last_acc = None;
        let start_key = self.make_key(&start);
        let start_shard = get_shard_index(&start_key);

        for i in start_shard..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let seek_key = if i == start_shard {
                    start_key
                } else {
                    let mut k = [0u8; KEY_SIZE];
                    k[0] = Self::TABLE_ID;
                    k[1] = (i as u8) << 2;
                    k
                };
                let mut it = db.iter(seek_key);
                while let Some(step) = it.next_kv_with(|key, value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let account = Account::from_bytes(key[1..33].try_into().unwrap());
                    let mut stream = BufferReader::new(value);
                    Ok(AccountInfo::deserialize(&mut stream).ok().map(|info| (account, info)))
                }) {
                    match step {
                        Ok(Some((account, info))) => {
                            last_acc = Some(account);
                            out.push((account, info));
                            if out.len() >= max_count {
                                return (out, last_acc, false);
                            }
                        }
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
        (out, last_acc, true)
    }

    pub fn iter(&self, start: Account) -> alloc::vec::Vec<(Account, AccountInfo)> {
        let mut results = alloc::vec::Vec::new();
        self.for_each(start, |acc, info| results.push((acc, info)));
        results
    }
}
