use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use rsnano_core::{BlockHash, PublicKey, Signature};
use rsnano_messages::ConfirmAck;
use spin::{Mutex, RwLock};

/// Fixed-size 2-way set-associative cache mapping 8-byte block hash prefixes to full 32-byte
/// `BlockHash`es for zero-allocation short-hash Ed25519 vote resolution.
///
/// Memory footprint: `8,192 sets × 2 ways × 32 B = 512 KiB` (+ 8 KiB replacement bits).
pub struct ShortHashCache {
    inner: RwLock<ShortHashTable>,
}

struct ShortHashTable {
    entries: Vec<[BlockHash; 2]>,
    next_way: Vec<u8>,
}

impl ShortHashCache {
    const NUM_SETS: usize = 8192;
    const SET_MASK: usize = Self::NUM_SETS - 1;

    pub fn new() -> Self {
        Self {
            inner: RwLock::new(ShortHashTable {
                entries: vec![[BlockHash::zero(); 2]; Self::NUM_SETS],
                next_way: vec![0u8; Self::NUM_SETS],
            }),
        }
    }

    #[inline]
    fn set_index(prefix: &[u8; ConfirmAck::SHORT_HASH_LEN]) -> usize {
        (u64::from_le_bytes(*prefix) as usize) & Self::SET_MASK
    }

    #[inline]
    fn insert_locked(table: &mut ShortHashTable, hash: BlockHash) {
        if hash.is_zero() {
            return;
        }
        let prefix = ConfirmAck::short_hash_prefix(&hash);
        let idx = Self::set_index(&prefix);
        let set = &mut table.entries[idx];
        if set[0] == hash || set[1] == hash {
            return;
        }
        let way = (table.next_way[idx] & 1) as usize;
        set[way] = hash;
        table.next_way[idx] ^= 1;
    }

    pub fn insert(&self, hash: BlockHash) {
        if hash.is_zero() {
            return;
        }
        let mut table = self.inner.write();
        Self::insert_locked(&mut table, hash);
    }

    pub fn insert_slice(&self, hashes: &[BlockHash]) {
        if hashes.is_empty() {
            return;
        }
        let mut table = self.inner.write();
        for &hash in hashes {
            Self::insert_locked(&mut table, hash);
        }
    }

    pub fn resolve(&self, prefix: &[u8; ConfirmAck::SHORT_HASH_LEN]) -> Option<BlockHash> {
        let idx = Self::set_index(prefix);
        let table = self.inner.read();
        let set = &table.entries[idx];
        for candidate in set {
            if !candidate.is_zero()
                && candidate.as_bytes()[..ConfirmAck::SHORT_HASH_LEN] == *prefix
            {
                return Some(*candidate);
            }
        }
        None
    }

    /// Resolves every 8-byte prefix in `prefixes` under a single read lock.
    /// Returns `None` on the first miss so the caller can trigger full-vote fallback.
    pub fn resolve_all(
        &self,
        prefixes: &[[u8; ConfirmAck::SHORT_HASH_LEN]],
    ) -> Option<Vec<BlockHash>> {
        let table = self.inner.read();
        let mut resolved = Vec::with_capacity(prefixes.len());
        for prefix in prefixes {
            let idx = Self::set_index(prefix);
            let set = &table.entries[idx];
            let mut found = None;
            for candidate in set {
                if !candidate.is_zero()
                    && candidate.as_bytes()[..ConfirmAck::SHORT_HASH_LEN] == *prefix
                {
                    found = Some(*candidate);
                    break;
                }
            }
            resolved.push(found?);
        }
        Some(resolved)
    }
}

impl Default for ShortHashCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Fixed-size 2-way set-associative cache of recently sent full 32-byte-hash `ConfirmAck`s
/// so a sender can immediately answer a peer's `SHORT_HASH_FALLBACK_FLAG` request with the
/// exact original full Ed25519 `ConfirmAck`.
pub struct RecentVoteRelayCache {
    inner: Mutex<RecentVoteTable>,
}

struct RecentVoteTable {
    entries: Vec<[Option<ConfirmAck>; 2]>,
    next_way: Vec<u8>,
}

impl RecentVoteRelayCache {
    const NUM_SETS: usize = 128; // 256 recent votes
    const SET_MASK: usize = Self::NUM_SETS - 1;

    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RecentVoteTable {
                entries: vec![[None, None]; Self::NUM_SETS],
                next_way: vec![0u8; Self::NUM_SETS],
            }),
        }
    }

    #[inline]
    fn set_index(signature: &Signature) -> usize {
        let mut key = [0u8; 8];
        key.copy_from_slice(&signature.as_bytes()[..8]);
        (u64::from_le_bytes(key) as usize) & Self::SET_MASK
    }

    pub fn record(&self, ack: &ConfirmAck) {
        if ack.is_short_hash() || ack.is_short_hash_fallback_request() {
            return;
        }
        let idx = Self::set_index(&ack.vote().signature);
        let mut guard = self.inner.lock();
        let table = &mut *guard;
        let set = &mut table.entries[idx];
        for slot in set.iter() {
            if let Some(existing) = slot {
                if existing.vote().voter == ack.vote().voter
                    && existing.vote().signature == ack.vote().signature
                {
                    return;
                }
            }
        }
        let way = (table.next_way[idx] & 1) as usize;
        set[way] = Some(ack.clone());
        table.next_way[idx] ^= 1;
    }

    pub fn lookup(&self, voter: &PublicKey, signature: &Signature) -> Option<ConfirmAck> {
        let idx = Self::set_index(signature);
        let table = self.inner.lock();
        let set = &table.entries[idx];
        for slot in set.iter().flatten() {
            if slot.vote().voter == *voter && slot.vote().signature == *signature {
                return Some(slot.clone());
            }
        }
        None
    }
}

impl Default for RecentVoteRelayCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared state & lightweight counters for negotiated short-hash Ed25519 vote relaying.
pub struct ShortVoteRelayState {
    pub hashes: ShortHashCache,
    pub recent_votes: RecentVoteRelayCache,
    pub sent_short: AtomicU64,
    pub recv_short_hit: AtomicU64,
    pub recv_short_miss: AtomicU64,
    pub fallback_sent: AtomicU64,
}

impl ShortVoteRelayState {
    pub fn new() -> Self {
        Self {
            hashes: ShortHashCache::new(),
            recent_votes: RecentVoteRelayCache::new(),
            sent_short: AtomicU64::new(0),
            recv_short_hit: AtomicU64::new(0),
            recv_short_miss: AtomicU64::new(0),
            fallback_sent: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record_sent_short(&self) {
        self.sent_short.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_recv_short_hit(&self) {
        self.recv_short_hit.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_recv_short_miss(&self) {
        self.recv_short_miss.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_fallback_sent(&self) {
        self.fallback_sent.fetch_add(1, Ordering::Relaxed);
    }
}

impl Default for ShortVoteRelayState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsnano_core::{PrivateKey, Vote};

    #[test]
    fn short_hash_cache_insert_and_resolve() {
        let cache = ShortHashCache::new();
        let h1 = BlockHash::from_bytes([0x11; 32]);
        let h2 = BlockHash::from_bytes([0x22; 32]);
        let h3 = BlockHash::from_bytes([0x33; 32]);
        cache.insert_slice(&[h1, h2]);

        let p1 = ConfirmAck::short_hash_prefix(&h1);
        let p2 = ConfirmAck::short_hash_prefix(&h2);
        let p3 = ConfirmAck::short_hash_prefix(&h3);

        assert_eq!(cache.resolve(&p1), Some(h1));
        assert_eq!(cache.resolve(&p2), Some(h2));
        assert_eq!(cache.resolve(&p3), None);
        assert_eq!(cache.resolve_all(&[p1, p2]), Some(vec![h1, h2]));
        assert_eq!(cache.resolve_all(&[p1, p3]), None);
    }

    #[test]
    fn recent_vote_relay_cache_roundtrip() {
        let cache = RecentVoteRelayCache::new();
        let vote = Vote::new(
            &PrivateKey::from(7),
            rsnano_core::utils::UnixMillisTimestamp::new(10),
            1,
            vec![BlockHash::from(123), BlockHash::from(456)],
        );
        let full_ack = ConfirmAck::new_with_rebroadcasted_vote(vote.clone());
        let short_ack = full_ack.to_short_hash();

        cache.record(&full_ack);
        // Recording a short-hash ack must not overwrite the full ack
        cache.record(&short_ack);

        let looked_up = cache.lookup(&vote.voter, &vote.signature).unwrap();
        assert_eq!(looked_up, full_ack);
        assert!(!looked_up.is_short_hash());
    }
}
