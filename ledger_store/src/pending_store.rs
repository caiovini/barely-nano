use rsnano_core::{Account, BlockHash, PendingKey, PendingInfo, utils::{Deserialize, BufferReader}};
use kernel_common::storage::{SHARDS, get_shard_index, SHARD_COUNT};
use kernel_common::storage::btree::KEY_SIZE;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

const HOT_PENDING_WAYS: usize = 8;
const HOT_PENDING_SETS: usize = 64; // 64 shards * 64 sets * 8 ways = 32,768 hot pending entries (8-way in .bss)

const _: () = assert!(!core::mem::needs_drop::<PendingInfo>());

#[repr(C, align(64))]
struct HotPendingSet {
    gens: [u32; HOT_PENDING_WAYS],
    tags: [u32; HOT_PENDING_WAYS],
    keys: [PendingKey; HOT_PENDING_WAYS],
    infos: [core::mem::MaybeUninit<PendingInfo>; HOT_PENDING_WAYS],
}

impl HotPendingSet {
    const EMPTY: Self = Self {
        gens: [0; HOT_PENDING_WAYS],
        tags: [0; HOT_PENDING_WAYS],
        keys: [PendingKey {
            receiving_account: Account::zero(),
            send_block_hash: BlockHash::zero(),
        }; HOT_PENDING_WAYS],
        infos: [const { core::mem::MaybeUninit::zeroed() }; HOT_PENDING_WAYS],
    };
}

static HOT_PENDING: [spin::Mutex<[HotPendingSet; HOT_PENDING_SETS]>; SHARD_COUNT] =
    [const { spin::Mutex::new([const { HotPendingSet::EMPTY }; HOT_PENDING_SETS]) }; SHARD_COUNT];

#[inline]
fn hot_pending_set(key: &PendingKey) -> (usize, usize, usize, u32) {
    let acc_b = key.receiving_account.as_bytes();
    let hash_b = key.send_block_hash.as_bytes();
    let shard = (acc_b[0] >> 2) as usize;
    let w = u32::from_ne_bytes([acc_b[1], acc_b[2], acc_b[3], acc_b[4]])
        ^ u32::from_ne_bytes([hash_b[0], hash_b[1], hash_b[2], hash_b[3]]).rotate_left(13);
    let h = w.wrapping_mul(0x9E37_79B9);
    let set_idx = (h >> 26) as usize & (HOT_PENDING_SETS - 1);
    let victim_way = ((h >> 23) as usize) & (HOT_PENDING_WAYS - 1);
    (shard, set_idx, victim_way, h)
}

#[inline]
fn hot_pending_prefetch(key: &PendingKey) {
    let (shard, set_idx, _, _) = hot_pending_set(key);
    // SAFETY: `set_idx < HOT_PENDING_SETS`; `prefetch_read` issues a non-faulting Zicbop
    // `prefetch.r` cache hint for the 64-byte `(gens, tags)` header of `HotPendingSet[set_idx]`.
    let ptr = unsafe {
        (&HOT_PENDING[shard] as *const _ as *const HotPendingSet).add(set_idx) as *const u8
    };
    kernel_common::storage::prefetch_read(ptr);
}

#[inline]
fn hot_pending_get(key: &PendingKey) -> Option<PendingInfo> {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, set_idx, _, tag) = hot_pending_set(key);
    let guard = HOT_PENDING[shard].lock();
    let set = &guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_gen_tag(&set.gens, &set.tags, gen, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.keys[way] == *key {
            // SAFETY: `set.infos[way]` was initialized with a valid `PendingInfo` before `set.gens[way]` was set to `gen > 0`.
            return Some(unsafe { set.infos[way].assume_init_ref().clone() });
        }
        mask &= mask - 1;
    }
    None
}

#[inline]
fn hot_pending_exists(key: &PendingKey) -> bool {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, set_idx, _, tag) = hot_pending_set(key);
    let guard = HOT_PENDING[shard].lock();
    let set = &guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_gen_tag(&set.gens, &set.tags, gen, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.keys[way] == *key {
            return true;
        }
        mask &= mask - 1;
    }
    false
}

#[inline]
fn hot_pending_put_in_shard(
    guard: &mut [HotPendingSet; HOT_PENDING_SETS],
    gen: u32,
    key: &PendingKey,
    info: &PendingInfo,
) {
    let (_, set_idx, victim_way, tag) = hot_pending_set(key);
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
        if set.keys[way] == *key {
            target_way = way;
            break;
        }
        hit_mask &= hit_mask - 1;
    }
    set.gens[target_way] = gen;
    set.tags[target_way] = tag;
    set.keys[target_way] = key.clone();
    set.infos[target_way] = core::mem::MaybeUninit::new(info.clone());
}

#[inline]
fn hot_pending_del_in_shard(
    guard: &mut [HotPendingSet; HOT_PENDING_SETS],
    key: &PendingKey,
) {
    let (_, set_idx, _, tag) = hot_pending_set(key);
    let set = &mut guard[set_idx];
    let mut mask = kernel_common::storage::match_8way_tag(&set.tags, tag);
    while mask != 0 {
        let way = mask.trailing_zeros() as usize;
        if set.keys[way] == *key {
            set.gens[way] = 0;
        }
        mask &= mask - 1;
    }
}

#[inline]
fn hot_pending_put(key: &PendingKey, info: &PendingInfo) {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, _, _, _) = hot_pending_set(key);
    let mut guard = HOT_PENDING[shard].lock();
    hot_pending_put_in_shard(&mut guard, gen, key, info);
}

#[inline]
fn hot_pending_del(key: &PendingKey) {
    let (shard, _, _, _) = hot_pending_set(key);
    let mut guard = HOT_PENDING[shard].lock();
    hot_pending_del_in_shard(&mut guard, key);
}

pub struct BtreePendingStore {}

/// Compact 16-byte handle for partitioning and sorting deferred pending mutations without
/// cloning or swapping 120-byte `(PendingKey, Option<PendingInfo>)` tuples.
#[derive(Clone, Copy)]
pub struct PendingSortEntry {
    pub key_hi: u64,
    pub idx: u32,
}

impl PendingSortEntry {
    #[inline]
    pub fn new(key: &PendingKey, idx: u32) -> Self {
        let b = key.receiving_account.as_bytes();
        let key_hi = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        Self { key_hi, idx }
    }

    #[inline]
    pub fn shard(self) -> usize {
        (self.key_hi >> 58) as usize
    }
}

impl BtreePendingStore {
    pub const TABLE_ID: u8 = 7;

    pub fn new() -> Self {
        Self {}
    }

    #[inline]
    pub fn prefetch_hot(&self, key: &PendingKey) {
        if !cfg!(test) {
            hot_pending_prefetch(key);
        }
    }

    #[inline]
    pub fn get_hot(&self, key: &PendingKey) -> Option<PendingInfo> {
        if !cfg!(test) {
            hot_pending_get(key)
        } else {
            None
        }
    }

    #[inline]
    pub fn is_hot(&self, key: &PendingKey) -> bool {
        !cfg!(test) && hot_pending_exists(key)
    }

    pub fn put(&self, key: &PendingKey, info: &PendingInfo) {
        let mut key_bytes = [0u8; KEY_SIZE];
        key_bytes[0] = Self::TABLE_ID;
        key_bytes[1..65].copy_from_slice(&key.to_bytes());

        let mut val_bytes = [0u8; 49];
        let len = info.serialize_compact(&mut val_bytes);
        
        let shard_idx = get_shard_index(&key_bytes);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(btree) = lock.as_mut() {
            btree.insert(key_bytes, &val_bytes[0..len]);
            drop(lock);
            if !cfg!(test) {
                hot_pending_put(key, info);
            }
        }
    }

    pub fn get(&self, key: &PendingKey) -> Option<PendingInfo> {
        if !cfg!(test) {
            if let Some(cached) = hot_pending_get(key) {
                return Some(cached);
            }
        }
        let mut key_bytes = [0u8; KEY_SIZE];
        key_bytes[0] = Self::TABLE_ID;
        key_bytes[1..65].copy_from_slice(&key.to_bytes());

        let shard_idx = get_shard_index(&key_bytes);
        let mut lock = SHARDS[shard_idx].lock();
        let btree = lock.as_mut()?;
        let found = btree
            .get_with(&key_bytes, PendingInfo::deserialize_compact)
            .flatten();
        drop(lock);
        if !cfg!(test) {
            if let Some(ref info) = found {
                hot_pending_put(key, info);
            }
        }
        found
    }

    pub fn del(&self, key: &PendingKey) {
        if !cfg!(test) {
            hot_pending_del(key);
        }
        let mut key_bytes = [0u8; KEY_SIZE];
        key_bytes[0] = Self::TABLE_ID;
        key_bytes[1..65].copy_from_slice(&key.to_bytes());

        let shard_idx = get_shard_index(&key_bytes);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(btree) = lock.as_mut() {
            btree.delete(key_bytes);
        }
    }

    /// Applies a key-sorted slice of `(PendingKey, Option<PendingInfo>)` (`Some` = insert, `None` = delete),
    /// acquiring each shard B-Tree lock and `HOT_PENDING` shard lock at most once per shard.
    pub fn flush_batch(&self, items: &[(PendingKey, Option<PendingInfo>)]) {
        if items.is_empty() {
            return;
        }
        let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
        let mut key_bytes = [0u8; KEY_SIZE];
        key_bytes[0] = Self::TABLE_ID;
        let mut val_bytes = [0u8; 49];
        let mut i = 0;
        let n = items.len();
        while i < n {
            let shard_idx = (items[i].0.receiving_account.as_bytes()[0] >> 2) as usize;
            let mut j = i + 1;
            while j < n
                && ((items[j].0.receiving_account.as_bytes()[0] >> 2) as usize) == shard_idx
            {
                j += 1;
            }
            let shard_items = &items[i..j];
            let mut has_db = false;
            {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(btree) = lock.as_mut() {
                    has_db = true;
                    btree.prefetch_keys_iter(shard_items.len(), |idx| {
                        let pk = &shard_items[idx].0;
                        let mut k = [0u8; KEY_SIZE];
                        k[0] = Self::TABLE_ID;
                        k[1..33].copy_from_slice(pk.receiving_account.as_bytes());
                        k[33..65].copy_from_slice(pk.send_block_hash.as_bytes());
                        k
                    });
                    for (key, op) in shard_items {
                        key_bytes[1..33].copy_from_slice(key.receiving_account.as_bytes());
                        key_bytes[33..65].copy_from_slice(key.send_block_hash.as_bytes());
                        match op {
                            Some(info) => {
                                let len = info.serialize_compact(&mut val_bytes);
                                btree.insert(key_bytes, &val_bytes[0..len]);
                            }
                            None => {
                                btree.delete(key_bytes);
                            }
                        }
                    }
                }
            }
            if has_db && !cfg!(test) {
                let mut hot_guard = HOT_PENDING[shard_idx].lock();
                for (key, op) in shard_items {
                    match op {
                        Some(info) => hot_pending_put_in_shard(&mut hot_guard, gen, key, info),
                        None => hot_pending_del_in_shard(&mut hot_guard, key),
                    }
                }
            }
            i = j;
        }
    }

    /// Applies key-sorted `PendingSortEntry` handles directly from a read-only batch arena slice
    /// without cloning `PendingKey` or `PendingInfo`.
    pub fn flush_batch_indexed<'a, F>(&self, sorted_indices: &[PendingSortEntry], get_item: F)
    where
        F: Fn(usize) -> (&'a PendingKey, Option<&'a PendingInfo>),
    {
        if sorted_indices.is_empty() {
            return;
        }
        let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
        let mut key_bytes = [0u8; KEY_SIZE];
        key_bytes[0] = Self::TABLE_ID;
        let mut val_bytes = [0u8; 49];
        let mut i = 0;
        let n = sorted_indices.len();
        while i < n {
            let shard_idx = sorted_indices[i].shard();
            let mut j = i + 1;
            while j < n && sorted_indices[j].shard() == shard_idx {
                j += 1;
            }
            let shard_indices = &sorted_indices[i..j];
            let mut has_db = false;
            {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(btree) = lock.as_mut() {
                    has_db = true;
                    let sn = shard_indices.len();
                    btree.prefetch_keys_iter(sn, |idx| {
                        let (pk, _) = get_item(shard_indices[idx].idx as usize);
                        let mut k = [0u8; KEY_SIZE];
                        k[0] = Self::TABLE_ID;
                        k[1..33].copy_from_slice(pk.receiving_account.as_bytes());
                        k[33..65].copy_from_slice(pk.send_block_hash.as_bytes());
                        k
                    });
                    for (k, entry) in shard_indices.iter().enumerate() {
                        if !cfg!(test) && k + 4 < sn {
                            let (ahead_k, _) = get_item(shard_indices[k + 4].idx as usize);
                            kernel_common::storage::prefetch_read(
                                ahead_k as *const PendingKey as *const u8,
                            );
                        }
                        let (key, op) = get_item(entry.idx as usize);
                        key_bytes[1..33].copy_from_slice(key.receiving_account.as_bytes());
                        key_bytes[33..65].copy_from_slice(key.send_block_hash.as_bytes());
                        match op {
                            Some(info) => {
                                let len = info.serialize_compact(&mut val_bytes);
                                btree.insert(key_bytes, &val_bytes[0..len]);
                            }
                            None => {
                                btree.delete(key_bytes);
                            }
                        }
                    }
                }
            }
            if has_db && !cfg!(test) {
                let mut hot_guard = HOT_PENDING[shard_idx].lock();
                let sn = shard_indices.len();
                for (k, entry) in shard_indices.iter().enumerate() {
                    if k + 3 < sn {
                        let (ahead_k, _) = get_item(shard_indices[k + 3].idx as usize);
                        let (_, ahead_set, _, _) = hot_pending_set(ahead_k);
                        // SAFETY: `ahead_set < HOT_PENDING_SETS` within `hot_guard`.
                        let set_ptr = unsafe {
                            (hot_guard.as_ptr()).add(ahead_set) as *const u8
                        };
                        kernel_common::storage::prefetch_read(set_ptr);
                    }
                    let (key, op) = get_item(entry.idx as usize);
                    match op {
                        Some(info) => hot_pending_put_in_shard(&mut hot_guard, gen, key, info),
                        None => hot_pending_del_in_shard(&mut hot_guard, key),
                    }
                }
            }
            i = j;
        }
    }

    /// Batch-prefetches non-resident B-Tree leaf pages for a sorted slice of `PendingKey`s across
    /// K3's 64 shards (`>> 2`), skipping keys already present in `.bss` `HOT_PENDING`.
    pub fn prefetch_sorted_keys(&self, sorted_keys: &[PendingKey]) {
        if sorted_keys.len() <= 1 {
            return;
        }
        let mut i = 0;
        let n = sorted_keys.len();
        while i < n {
            let shard_idx = (sorted_keys[i].receiving_account.as_bytes()[0] >> 2) as usize;
            let mut j = i + 1;
            while j < n
                && ((sorted_keys[j].receiving_account.as_bytes()[0] >> 2) as usize) == shard_idx
            {
                j += 1;
            }
            let slice = &sorted_keys[i..j];
            if slice.len() > 1 {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(btree) = lock.as_mut() {
                    btree.prefetch_keys_iter(slice.len(), |idx| {
                        let pk = &slice[idx];
                        if !cfg!(test) && hot_pending_exists(pk) {
                            return [0u8; KEY_SIZE];
                        }
                        let mut k = [0u8; KEY_SIZE];
                        k[0] = Self::TABLE_ID;
                        k[1..33].copy_from_slice(pk.receiving_account.as_bytes());
                        k[33..65].copy_from_slice(pk.send_block_hash.as_bytes());
                        k
                    });
                }
            }
            i = j;
        }
    }

    /// Returns true if at least one pending entry exists for `account`.
    /// Stops at the first match instead of collecting every entry (O(log n), no allocation
    /// per entry), unlike `iter_for_account`.
    pub fn exists_for_account(&self, account: &rsnano_core::Account) -> bool {
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        start_key[1..33].copy_from_slice(account.as_bytes());

        let shard_idx = get_shard_index(&start_key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(btree) = lock.as_mut() {
            if let Some(k) = btree.first_key_from(&start_key) {
                return k[0] == Self::TABLE_ID && &k[1..33] == account.as_bytes();
            }
        }
        false
    }

    pub fn iter_for_account(&self, account: &rsnano_core::Account) -> Vec<(PendingKey, PendingInfo)> {
        let mut results = Vec::new();
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        start_key[1..33].copy_from_slice(account.as_bytes());

        let shard_idx = get_shard_index(&start_key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(btree) = lock.as_mut() {
            let mut it = btree.iter(start_key);
            while let Some(step) = it.next_kv_with(|k, v| {
                if k[0] != Self::TABLE_ID || &k[1..33] != account.as_bytes() {
                    return Err(());
                }
                if let Some(info) = PendingInfo::deserialize_compact(v) {
                    let mut key_reader = BufferReader::new(&k[1..]);
                    if let Ok(key) = PendingKey::deserialize(&mut key_reader) {
                        return Ok(Some((key, info)));
                    }
                }
                Ok(None)
            }) {
                match step {
                    Ok(Some(item)) => results.push(item),
                    Ok(None) => {}
                    Err(()) => break,
                }
            }
        }
        results
    }

    pub fn for_each_from_while<F>(&self, start: PendingKey, mut f: F)
    where
        F: FnMut(PendingKey, PendingInfo) -> bool,
    {
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        start_key[1..65].copy_from_slice(&start.to_bytes());

        let start_shard = get_shard_index(&start_key);

        for i in start_shard..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(btree) = lock.as_mut() {
                let seek_key = if i == start_shard {
                    start_key
                } else {
                    let mut k = [0u8; KEY_SIZE];
                    k[0] = Self::TABLE_ID;
                    k[1] = (i as u8) << 2;
                    k
                };
                let mut it = btree.iter(seek_key);
                while let Some(step) = it.next_kv_with(|k, v| {
                    if k[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let Some(info) = PendingInfo::deserialize_compact(v) else {
                        return Ok(None);
                    };
                    let mut key_reader = BufferReader::new(&k[1..]);
                    if let Ok(key) = PendingKey::deserialize(&mut key_reader) {
                        return Ok(Some((key, info)));
                    }
                    Ok(None)
                }) {
                    match step {
                        Ok(Some((key, info))) => {
                            if !f(key, info) {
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

    pub fn for_each_while<F>(&self, f: F)
    where
        F: FnMut(PendingKey, PendingInfo) -> bool,
    {
        self.for_each_from_while(PendingKey::new(Account::zero(), BlockHash::zero()), f)
    }

    pub fn for_each_from<F>(&self, start: PendingKey, mut f: F)
    where
        F: FnMut(PendingKey, PendingInfo),
    {
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        start_key[1..65].copy_from_slice(&start.to_bytes());

        let start_shard = get_shard_index(&start_key);

        for i in start_shard..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(btree) = lock.as_mut() {
                let seek_key = if i == start_shard {
                    start_key
                } else {
                    let mut k = [0u8; KEY_SIZE];
                    k[0] = Self::TABLE_ID;
                    k[1] = (i as u8) << 2;
                    k
                };
                let mut it = btree.iter(seek_key);
                while let Some(step) = it.next_kv_with(|k, v| {
                    if k[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let Some(info) = PendingInfo::deserialize_compact(v) else {
                        return Ok(None);
                    };
                    let mut key_reader = BufferReader::new(&k[1..]);
                    if let Ok(key) = PendingKey::deserialize(&mut key_reader) {
                        return Ok(Some((key, info)));
                    }
                    Ok(None)
                }) {
                    match step {
                        Ok(Some((key, info))) => f(key, info),
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
    }

    pub fn iter_range(&self, start: PendingKey) -> Vec<(PendingKey, PendingInfo)> {
        let mut results: Vec<(PendingKey, PendingInfo)> = Vec::with_capacity(32);
        let mut visited = 0usize;
        self.for_each_from_while(start, |key, info| {
            visited += 1;
            if results.last().map(|(k, _)| k.receiving_account) != Some(key.receiving_account) {
                results.push((key, info));
            }
            results.len() < 32 && visited < 256
        });
        results
    }

    pub fn for_each<F>(&self, mut f: F)
    where
        F: FnMut(PendingKey, PendingInfo),
    {
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;

        for i in 0..SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(btree) = lock.as_mut() {
                let mut it = btree.iter(start_key);
                while let Some(step) = it.next_kv_with(|k, v| {
                    if k[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let Some(info) = PendingInfo::deserialize_compact(v) else {
                        return Ok(None);
                    };
                    let mut key_reader = BufferReader::new(&k[1..]);
                    if let Ok(key) = PendingKey::deserialize(&mut key_reader) {
                        return Ok(Some((key, info)));
                    }
                    Ok(None)
                }) {
                    match step {
                        Ok(Some((key, info))) => f(key, info),
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
    }

    pub fn iter(&self) -> Vec<(PendingKey, PendingInfo)> {
        let mut results = Vec::new();
        self.for_each(|key, info| results.push((key, info)));
        results
    }
}
