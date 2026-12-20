use rsnano_core::{PublicKey, Amount, utils::{Serialize, Deserialize, BufferReader, MutStreamAdapter}};
use kernel_common::storage::{SHARDS, get_shard_index, SHARD_COUNT};
use kernel_common::storage::btree::KEY_SIZE;
use core::sync::atomic::Ordering;

const HOT_REP_SLOTS: usize = 64; // 16 shards * 64 slots = 1,024 hot representatives (in .bss)

#[derive(Clone, Copy)]
struct HotRepEntry {
    gen: u32,
    present: u32,
    rep: PublicKey,
    amount: Amount,
}

impl HotRepEntry {
    const EMPTY: Self = Self {
        gen: 0,
        present: 0,
        rep: PublicKey::zero(),
        amount: Amount::zero(),
    };
}

static HOT_REP_WEIGHTS: [spin::Mutex<[HotRepEntry; HOT_REP_SLOTS]>; SHARD_COUNT] =
    [const { spin::Mutex::new([HotRepEntry::EMPTY; HOT_REP_SLOTS]) }; SHARD_COUNT];

#[inline]
fn hot_rep_slot(pub_key: &PublicKey) -> (usize, usize) {
    let b = pub_key.as_bytes();
    let shard = (b[0] >> 4) as usize;
    let w = u32::from_ne_bytes([b[1], b[2], b[3], b[4]]);
    let slot = (w.wrapping_mul(0x9E37_79B9) >> 26) as usize & (HOT_REP_SLOTS - 1);
    (shard, slot)
}

#[inline]
fn hot_rep_get(pub_key: &PublicKey) -> Option<Option<Amount>> {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, slot) = hot_rep_slot(pub_key);
    let guard = HOT_REP_WEIGHTS[shard].lock();
    let entry = &guard[slot];
    if entry.gen == gen && entry.rep == *pub_key {
        return Some(if entry.present != 0 {
            Some(entry.amount)
        } else {
            None
        });
    }
    None
}

#[inline]
fn hot_rep_put(pub_key: PublicKey, amount: Option<Amount>) {
    let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
    let (shard, slot) = hot_rep_slot(&pub_key);
    let (present, val) = match amount {
        Some(a) => (1u32, a),
        None => (0u32, Amount::zero()),
    };
    HOT_REP_WEIGHTS[shard].lock()[slot] = HotRepEntry {
        gen,
        present,
        rep: pub_key,
        amount: val,
    };
}

pub struct BtreeRepWeightStore {}

impl BtreeRepWeightStore {
    pub const TABLE_ID: u8 = 12;

    pub fn new() -> Self {
        Self {}
    }

    fn make_key(&self, pub_key: &PublicKey) -> [u8; KEY_SIZE] {
        let mut key = [0u8; KEY_SIZE];
        key[0] = Self::TABLE_ID;
        key[1..33].copy_from_slice(pub_key.as_bytes());
        key
    }

    pub fn put(&self, pub_key: PublicKey, amount: Amount) {
        let key = self.make_key(&pub_key);
        let mut buffer = [0u8; 32];
        let mut adapter = MutStreamAdapter::new(&mut buffer);
        amount.serialize(&mut adapter);
        let len = adapter.bytes_written();
        
        let shard_idx = get_shard_index(&key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            db.insert(key, &buffer[0..len]);
            drop(lock);
            if !cfg!(test) {
                hot_rep_put(pub_key, Some(amount));
            }
        }
    }

    pub fn get(&self, _tx: &dyn core::any::Any, pub_key: &PublicKey) -> Option<Amount> {
        if !cfg!(test) {
            if let Some(cached) = hot_rep_get(pub_key) {
                return cached;
            }
        }
        let key = self.make_key(pub_key);
        let shard_idx = get_shard_index(&key);
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            let found = db
                .get_with(&key, |value| {
                    let mut reader = BufferReader::new(value);
                    Amount::deserialize(&mut reader).ok()
                })
                .flatten();
            drop(lock);
            if !cfg!(test) {
                hot_rep_put(*pub_key, found);
            }
            return found;
        }
        None
    }

    /// Applies a key-sorted, deduplicated slice of `(PublicKey, delta)` in shard-grouped batches,
    /// locking each B-Tree shard and `HOT_REP_WEIGHTS` shard at most once and overwriting `delta`
    /// with the resulting `new_weight` in-place so the caller can update `RepWeightCache` under a
    /// single lock acquisition.
    pub fn add_batch_in_place(&self, items: &mut [(PublicKey, Amount)]) {
        if items.is_empty() {
            return;
        }
        let gen = kernel_common::storage::STORAGE_GEN.load(Ordering::Acquire);
        let mut key = [0u8; KEY_SIZE];
        key[0] = Self::TABLE_ID;
        let mut buffer = [0u8; 32];

        let mut i = 0;
        let n = items.len();
        while i < n {
            let shard_idx = (items[i].0.as_bytes()[0] >> 4) as usize;
            let mut j = i + 1;
            while j < n && ((items[j].0.as_bytes()[0] >> 4) as usize) == shard_idx {
                j += 1;
            }
            let shard_items = &mut items[i..j];

            // Probe hot cache once under the shard lock when small enough for a stack mask.
            let mut hot_prev: [Option<Option<Amount>>; 32] = [None; 32];
            if !cfg!(test) && shard_items.len() <= 32 {
                let hot_guard = HOT_REP_WEIGHTS[shard_idx].lock();
                for (k, (pub_key, _)) in shard_items.iter().enumerate() {
                    let (_, slot) = hot_rep_slot(pub_key);
                    let entry = &hot_guard[slot];
                    if entry.gen == gen && entry.rep == *pub_key {
                        hot_prev[k] = Some(if entry.present != 0 {
                            Some(entry.amount)
                        } else {
                            None
                        });
                    }
                }
            }

            let mut has_db = false;
            let mut present_mask = 0u32;
            {
                let mut lock = SHARDS[shard_idx].lock();
                if let Some(db) = lock.as_mut() {
                    has_db = true;
                    for (k, (pub_key, delta)) in shard_items.iter_mut().enumerate() {
                        key[1..33].copy_from_slice(pub_key.as_bytes());
                        let cached = if !cfg!(test) {
                            if k < 32 {
                                hot_prev[k]
                            } else {
                                hot_rep_get(pub_key)
                            }
                        } else {
                            None
                        };
                        let prev_opt = match cached {
                            Some(v) => v,
                            None => db
                                .get_with(&key, |value| {
                                    let mut reader = BufferReader::new(value);
                                    Amount::deserialize(&mut reader).ok()
                                })
                                .flatten(),
                        };
                        let previous_weight = prev_opt.unwrap_or_default();
                        let new_weight = previous_weight.wrapping_add(*delta);
                        let should_write = !new_weight.is_zero() || !previous_weight.is_zero();
                        if should_write {
                            let mut adapter = MutStreamAdapter::new(&mut buffer);
                            new_weight.serialize(&mut adapter);
                            let len = adapter.bytes_written();
                            db.insert(key, &buffer[0..len]);
                            if k < 32 {
                                present_mask |= 1u32 << k;
                            }
                        } else if prev_opt.is_some() && k < 32 {
                            present_mask |= 1u32 << k;
                        }
                        *delta = new_weight;
                    }
                } else {
                    for (_, delta) in shard_items.iter_mut() {
                        *delta = Amount::zero().wrapping_add(*delta);
                    }
                }
            }

            if has_db && !cfg!(test) {
                let mut hot_guard = HOT_REP_WEIGHTS[shard_idx].lock();
                for (k, (pub_key, new_weight)) in shard_items.iter().enumerate() {
                    let (_, slot) = hot_rep_slot(pub_key);
                    let present = if k < 32 {
                        u32::from((present_mask & (1u32 << k)) != 0)
                    } else {
                        1u32
                    };
                    hot_guard[slot] = HotRepEntry {
                        gen,
                        present,
                        rep: *pub_key,
                        amount: *new_weight,
                    };
                }
            }

            i = j;
        }
    }

    pub fn for_each<F>(&self, mut f: F)
    where
        F: FnMut(PublicKey, Amount),
    {
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        let mut count = 0usize;
        for i in 0..kernel_common::storage::SHARD_COUNT {
            let mut lock = SHARDS[i].lock();
            if let Some(db) = lock.as_mut() {
                let mut it = db.iter(start_key);
                while let Some(step) = it.next_kv_with(|key, value| {
                    if key[0] != Self::TABLE_ID {
                        return Err(());
                    }
                    let rep = PublicKey::from_bytes(key[1..33].try_into().unwrap());
                    let mut reader = BufferReader::new(value);
                    Ok(Amount::deserialize(&mut reader)
                        .ok()
                        .map(|amount| (rep, amount)))
                }) {
                    match step {
                        Ok(Some((rep, amount))) => {
                            f(rep, amount);
                            count += 1;
                            if count % 1000 == 0 {
                                kernel_common::watchdog::kick();
                            }
                        }
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
            }
        }
    }

    /// Scans up to `max_count` entries from `shard_idx` starting at `start_rep` (inclusive) into
    /// `out`. Returns `Some(next_rep)` if more entries may remain in this shard, or `None` once
    /// the shard's `TABLE_REP_WEIGHTS` range is exhausted.
    pub fn scan_shard_batch(
        &self,
        shard_idx: usize,
        start_rep: PublicKey,
        max_count: usize,
        out: &mut alloc::vec::Vec<(PublicKey, Amount)>,
    ) -> Option<PublicKey> {
        out.clear();
        if shard_idx >= SHARD_COUNT || max_count == 0 {
            return None;
        }
        let mut start_key = [0u8; KEY_SIZE];
        start_key[0] = Self::TABLE_ID;
        start_key[1..33].copy_from_slice(start_rep.as_bytes());

        let mut last_rep: Option<PublicKey> = None;
        let mut hit_limit = false;
        let mut lock = SHARDS[shard_idx].lock();
        if let Some(db) = lock.as_mut() {
            let mut it = db.iter(start_key);
            while let Some(step) = it.next_kv_with(|key, value| {
                if key[0] != Self::TABLE_ID {
                    return Err(());
                }
                let rep = PublicKey::from_bytes(key[1..33].try_into().unwrap());
                let mut reader = BufferReader::new(value);
                Ok(Amount::deserialize(&mut reader)
                    .ok()
                    .map(|amount| (rep, amount)))
            }) {
                match step {
                    Ok(Some((rep, amount))) => {
                        out.push((rep, amount));
                        last_rep = Some(rep);
                        if out.len() >= max_count {
                            hit_limit = true;
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(()) => break,
                }
            }
        }
        drop(lock);

        if !hit_limit {
            return None;
        }
        let mut bytes = *last_rep?.as_bytes();
        for b in bytes.iter_mut().rev() {
            if *b != 0xFF {
                *b += 1;
                return Some(PublicKey::from_bytes(bytes));
            }
            *b = 0;
        }
        None
    }
}
