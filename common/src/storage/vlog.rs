//! Crash-safe, 3-stripe append-only Block Value Log (`VLOG`).
//!
//! Separates immutable compact `SavedBlock` payloads (`<= 240` bytes without mutable 32-byte
//! `successor`) from the 64-shard B-Tree `TABLE_BLOCKS` index:
//! - `TABLE_BLOCKS` stores only a compact `9`-byte (`[0x80, vlog_addr_le]`) or `41`-byte
//!   (`[0xC0, vlog_addr_le, successor_32]`) index cell, shrinking `TABLE_BLOCKS` B-Tree leaves by
//!   `~3.5x` so `75M-100M+` block indices remain resident in K3's `12 GB` LPDDR5 sector cache.
//! - Block bodies append sequentially into 3 lock-isolated stripe logs (`Stripes 0..3`, matching
//!   Harts `6`, `5`, `7` shard partitions `0..21`, `21..42`, `42..64`), buffered in 4 KB-aligned
//!   in-RAM ring buffers (`256 KB` sequential NVMe flush bursts) so records never cross a 4 KB
//!   page boundary (`<= 1` single 4 KB NVMe read on cold lookup, `QD <= 63` scatter-prefetchable).
//! - Durability & power-loss recovery: at every WAL snapshot boundary, `current_positions()`
//!   captures `[pos_0, pos_1, pos_2]`; `flush_up_to()` persists all `VLOG` pages up to those byte
//!   offsets before the WAL `NVME_CMD_FLUSH` + `commit` block, and the WAL `commit` block +
//!   `HEADER_PAGE` (`Page 0`) record `[pos_0, pos_1, pos_2]` atomically with B-Tree state.

use super::{AlignedBlock, StorageError, GLOBAL_STORAGE};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

pub const VLOG_STRIPES: usize = 3;
const RECORD_MAGIC: u8 = 0xA5;
const RECORD_HDR_BYTES: usize = 4;
const MAX_PAYLOAD_BYTES: usize = 240;

#[cfg(not(test))]
const RING_PAGES: usize = 1024; // 1,024 * 4 KB = 4 MB per stripe (12 MB total across 3 stripes)
#[cfg(test)]
const RING_PAGES: usize = 64; // 64 * 4 KB = 256 KB per stripe in host unit tests

const RING_MASK: usize = RING_PAGES - 1;
/// Sequential flush chunk size in 4 KB pages (`64 * 4 KB = 256 KB` contiguous NVMe write).
#[cfg(not(test))]
const FLUSH_CHUNK_PAGES: u64 = 64;
#[cfg(test)]
const FLUSH_CHUNK_PAGES: u64 = 8;

static VLOG_ENABLED: AtomicBool = AtomicBool::new(false);
static VLOG_APPEND_ENABLED: AtomicBool = AtomicBool::new(false);
/// Profiling counters: [0]=appended_records, [1]=appended_bytes, [2]=ring_read_hits, [3]=nvme_reads.
pub static VLOG_STATS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

struct VlogStripe {
    base_block: u64,
    capacity_bytes: u64,
    /// Next byte offset to append (`0 .. capacity_bytes`).
    write_pos: u64,
    /// Number of **complete** 4 KB pages (`0 ..= write_pos / 4096`) already written to NVMe.
    flushed_full_pages: u64,
    /// Lowest page index guaranteed populated in `ring` during the current boot/wipe epoch.
    ring_valid_from_page: u64,
    /// Circular ring buffer of 4 KB pages holding `[flushed_full_pages ..= write_pos / 4096]`
    /// plus up to `RING_PAGES - FLUSH_CHUNK_PAGES` recently written pages for `O(1)` RAM reads.
    ring: Option<Box<[AlignedBlock]>>,
}

impl VlogStripe {
    const fn empty() -> Self {
        Self {
            base_block: 0,
            capacity_bytes: 0,
            write_pos: 0,
            flushed_full_pages: 0,
            ring_valid_from_page: 0,
            ring: None,
        }
    }

    fn ensure_ring_allocated(&mut self) -> &mut [AlignedBlock] {
        if self.ring.is_none() {
            let layout = alloc::alloc::Layout::from_size_align(
                RING_PAGES * core::mem::size_of::<AlignedBlock>(),
                4096,
            )
            .expect("valid vlog ring layout");
            // SAFETY: `layout` has non-zero size (`RING_PAGES * 4096`) and 4096-byte alignment;
            // `AlignedBlock` is `#[repr(align(64))] struct { bytes: [u8; 4096] }`, valid when zeroed.
            let boxed = unsafe {
                let ptr = alloc::alloc::alloc_zeroed(layout) as *mut AlignedBlock;
                if ptr.is_null() {
                    alloc::alloc::handle_alloc_error(layout);
                }
                Box::from_raw(core::slice::from_raw_parts_mut(ptr, RING_PAGES))
            };
            self.ring = Some(boxed);
        }
        self.ring.as_deref_mut().unwrap()
    }
}

static STRIPES: [Mutex<VlogStripe>; VLOG_STRIPES] = [
    Mutex::new(VlogStripe::empty()),
    Mutex::new(VlogStripe::empty()),
    Mutex::new(VlogStripe::empty()),
];

/// Maps a 64-shard index (`0..64`) to its dedicated lock-free VLOG stripe (`0..3`), matching the
/// 3-stripe ledger partition (`0..21` -> `0`, `21..42` -> `1`, `42..64` -> `2`).
#[inline(always)]
pub fn shard_to_stripe(shard_idx: usize) -> usize {
    if shard_idx < 21 {
        0
    } else if shard_idx < 42 {
        1
    } else {
        2
    }
}

#[inline(always)]
pub fn is_enabled() -> bool {
    VLOG_ENABLED.load(Ordering::Acquire)
}

#[inline(always)]
pub fn is_append_enabled() -> bool {
    VLOG_APPEND_ENABLED.load(Ordering::Acquire)
}

pub fn set_append_enabled(enabled: bool) {
    VLOG_APPEND_ENABLED.store(enabled && is_enabled(), Ordering::Release);
}

/// Disables `VLOG` (used when mounting legacy `SHARDSH4` or pruned inline drives without a `VLOG` region).
pub fn disable() {
    VLOG_APPEND_ENABLED.store(false, Ordering::Release);
    VLOG_ENABLED.store(false, Ordering::Release);
}

/// Initializes the 3 `VLOG` stripes starting at `vlog_base_page` (`total_vlog_pages` 4 KB pages)
/// and restores each stripe's recovered `write_pos` (loading any partial tail page from disk into
/// `ring` so subsequent appends preserve all committed records on that page).
pub fn init(vlog_base_page: usize, total_vlog_pages: usize, initial_pos: [u64; VLOG_STRIPES]) {
    let per_stripe_pages = total_vlog_pages / VLOG_STRIPES;
    if per_stripe_pages < 16 {
        VLOG_APPEND_ENABLED.store(false, Ordering::Release);
        VLOG_ENABLED.store(false, Ordering::Release);
        return;
    }

    let storage_opt = GLOBAL_STORAGE.lock().clone();
    for s in 0..VLOG_STRIPES {
        let mut st = STRIPES[s].lock();
        let _ = st.ensure_ring_allocated();
        st.base_block = (vlog_base_page + s * per_stripe_pages) as u64;
        st.capacity_bytes = (per_stripe_pages as u64) * 4096;
        let pos = initial_pos[s].min(st.capacity_bytes);
        let tail_page = pos / 4096;
        let in_page_off = (pos & 4095) as usize;
        st.write_pos = pos;
        st.flushed_full_pages = tail_page;
        st.ring_valid_from_page = tail_page;

        let ring_slot = (tail_page as usize) & RING_MASK;
        let base_block = st.base_block;
        let cap_bytes = st.capacity_bytes;
        let ring = st.ring.as_deref_mut().unwrap();
        ring[ring_slot].bytes.fill(0);
        if in_page_off > 0 && (tail_page * 4096) < cap_bytes {
            if let Some(ref storage) = storage_opt {
                let disk_block = (base_block + tail_page) as usize;
                let _ = storage
                    .lock()
                    .read_block(disk_block, &mut ring[ring_slot].bytes);
                ring[ring_slot].bytes[in_page_off..4096].fill(0);
            }
        }
    }
    VLOG_ENABLED.store(true, Ordering::Release);
    VLOG_APPEND_ENABLED.store(true, Ordering::Release);
}

/// Resets all 3 `VLOG` stripes to offset `0` (invoked on `wipe_blocks = true`).
pub fn reset_all() {
    if !is_enabled() {
        return;
    }
    for s in 0..VLOG_STRIPES {
        let mut st = STRIPES[s].lock();
        st.write_pos = 0;
        st.flushed_full_pages = 0;
        st.ring_valid_from_page = 0;
        if let Some(ring) = st.ring.as_deref_mut() {
            ring[0].bytes.fill(0);
        }
    }
}

/// Returns the current `[write_pos_0, write_pos_1, write_pos_2]` across all 3 stripes.
/// Called at the transaction-consistent WAL snapshot boundary.
pub fn current_positions() -> [u64; VLOG_STRIPES] {
    if !is_enabled() {
        return [0; VLOG_STRIPES];
    }
    [
        STRIPES[0].lock().write_pos,
        STRIPES[1].lock().write_pos,
        STRIPES[2].lock().write_pos,
    ]
}

/// Non-blocking snapshot of total bytes appended across all 3 VLOG stripes (in KiB).
/// Returns `Some(0)` when VLOG is disabled, or `None` if any stripe lock is currently held.
pub fn try_total_kb() -> Option<usize> {
    if !is_enabled() {
        return Some(0);
    }
    let mut sum = 0u64;
    for s in STRIPES.iter() {
        sum = sum.saturating_add(s.try_lock()?.write_pos);
    }
    Some((sum / 1024) as usize)
}

#[inline(always)]
pub fn pack_vlog_addr(stripe: usize, offset: u64) -> u64 {
    ((stripe as u64 & 0xFF) << 56) | (offset & 0x00FF_FFFF_FFFF_FFFF)
}

#[inline(always)]
pub fn unpack_vlog_addr(vlog_addr: u64) -> (usize, u64) {
    let stripe = ((vlog_addr >> 56) as usize) & 0xFF;
    let offset = vlog_addr & 0x00FF_FFFF_FFFF_FFFF;
    (stripe, offset)
}

fn write_storage_blocks(start_block: usize, bytes: &[u8]) -> Result<(), StorageError> {
    if let Some(res) = super::fast_write_blocks(start_block, bytes) {
        return res;
    }
    let Some(storage) = GLOBAL_STORAGE.lock().clone() else {
        return Err(StorageError::IoError);
    };
    let res = storage.lock().write_blocks(start_block, bytes);
    res
}

fn read_storage_block(block_id: usize, out: &mut [u8; 4096]) -> Result<(), StorageError> {
    if let Some(res) = super::fast_read_block(block_id, out) {
        return res;
    }
    let Some(storage) = GLOBAL_STORAGE.lock().clone() else {
        return Err(StorageError::IoError);
    };
    let res = storage.lock().read_block(block_id, out);
    res
}

/// Flushes contiguous full 4 KB pages from `st.flushed_full_pages` up to `target_full_page`
/// while keeping `ring` intact for lock-free/fast tail reads.
fn flush_full_pages_locked(st: &mut VlogStripe, target_full_page: u64) -> Result<(), StorageError> {
    let Some(ring) = st.ring.as_deref() else {
        return Ok(());
    };
    while st.flushed_full_pages < target_full_page {
        let cur = st.flushed_full_pages;
        let ring_idx = (cur as usize) & RING_MASK;
        let contig_in_ring = (RING_PAGES - ring_idx) as u64;
        let count = (target_full_page - cur)
            .min(FLUSH_CHUNK_PAGES)
            .min(contig_in_ring);
        let disk_start = (st.base_block + cur) as usize;
        // SAFETY: `AlignedBlock` is `repr(align(64))` `[u8; 4096]`, so `count` contiguous elements
        // starting at `ring_idx` form a valid `count * 4096` byte slice.
        let byte_slice = unsafe {
            core::slice::from_raw_parts(
                ring.as_ptr().add(ring_idx) as *const u8,
                (count as usize) * 4096,
            )
        };
        write_storage_blocks(disk_start, byte_slice)?;
        st.flushed_full_pages += count;
    }
    Ok(())
}

/// Appends a compact `SavedBlock` body (`payload.len() <= 240`, without trailing 32B successor)
/// to `stripe` (`0..3`) and returns the packed `u64` `vlog_addr`.
///
/// Never crosses a 4 KB page boundary: if `< 4 + payload.len()` bytes remain in the current 4 KB
/// page, advances to the start of the next 4 KB page (zeroing the tail padding).
pub fn append_record(stripe: usize, hash_bytes: &[u8; 32], payload: &[u8]) -> Option<u64> {
    if !is_append_enabled() || stripe >= VLOG_STRIPES || payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES {
        return None;
    }
    let rec_len = RECORD_HDR_BYTES + payload.len();
    let mut st = STRIPES[stripe].lock();
    if st.ring.is_none() {
        return None;
    }
    let mut pos = st.write_pos;
    let in_page = (pos & 4095) as usize;
    if in_page + rec_len > 4096 {
        // Pad remainder of current 4 KB page with 0 (len=0 sentinel) and advance to next page.
        let cur_page = pos / 4096;
        let cur_slot = (cur_page as usize) & RING_MASK;
        st.ring.as_deref_mut().unwrap()[cur_slot].bytes[in_page..4096].fill(0);
        pos = (cur_page + 1) * 4096;
    }
    if pos + (rec_len as u64) > st.capacity_bytes {
        return None;
    }

    let target_page = pos / 4096;
    // Safety backstop if a caller ever appends > `RING_PAGES - 4` pages without calling
    // `flush_ready_chunks(stripe)` outside its B-Tree shard lock.
    let safety_limit = (RING_PAGES as u64).saturating_sub(4).max(FLUSH_CHUNK_PAGES);
    if target_page.saturating_sub(st.flushed_full_pages) >= safety_limit {
        if flush_full_pages_locked(&mut st, target_page).is_err() {
            return None;
        }
    }

    let page_off = (pos & 4095) as usize;
    let slot = (target_page as usize) & RING_MASK;
    let ring = st.ring.as_deref_mut().unwrap();
    if page_off == 0 {
        ring[slot].bytes.fill(0);
    }
    let page_bytes = &mut ring[slot].bytes;
    page_bytes[page_off] = payload.len() as u8;
    page_bytes[page_off + 1] = RECORD_MAGIC;
    page_bytes[page_off + 2] = hash_bytes[0];
    page_bytes[page_off + 3] = hash_bytes[1];
    page_bytes[page_off + 4..page_off + rec_len].copy_from_slice(payload);

    st.write_pos = pos + (rec_len as u64);
    VLOG_STATS[0].fetch_add(1, Ordering::Relaxed);
    VLOG_STATS[1].fetch_add(rec_len as u64, Ordering::Relaxed);
    Some(pack_vlog_addr(stripe, pos))
}

/// Flushes sequential `256 KB` (`FLUSH_CHUNK_PAGES`) runs of completed 4 KB `VLOG` pages for
/// `stripe` when called outside B-Tree shard locks.
pub fn flush_ready_chunks(stripe: usize) {
    if !is_enabled() || stripe >= VLOG_STRIPES {
        return;
    }
    let mut st = STRIPES[stripe].lock();
    let full_page = st.write_pos / 4096;
    if full_page.saturating_sub(st.flushed_full_pages) >= FLUSH_CHUNK_PAGES {
        let _ = flush_full_pages_locked(&mut st, full_page);
    }
}

/// Ensures all `VLOG` data up to `target_pos[0..3]` (captured at a WAL snapshot boundary) is
/// written to NVMe before the WAL commit block and `NVME_CMD_FLUSH` barrier.
pub fn flush_up_to(target_pos: [u64; VLOG_STRIPES]) -> Result<(), StorageError> {
    if !is_enabled() {
        return Ok(());
    }
    let mut partial_copy = AlignedBlock::new();
    for s in 0..VLOG_STRIPES {
        let target = target_pos[s];
        if target == 0 {
            continue;
        }
        let target_full = target / 4096;
        let has_partial = (target & 4095) != 0;
        let mut partial_disk_block: Option<usize> = None;
        {
            let mut st = STRIPES[s].lock();
            let cur_full = st.write_pos / 4096;
            let flush_full_to = target_full.min(cur_full);
            flush_full_pages_locked(&mut st, flush_full_to)?;

            // If `target` ended mid-page AND that page has not yet become a flushed full page,
            // snapshot its 4 KB buffer under the stripe lock and write it to its home VLOG block.
            if has_partial && st.flushed_full_pages <= target_full {
                if let Some(ring) = st.ring.as_deref() {
                    let slot = (target_full as usize) & RING_MASK;
                    partial_copy.bytes.copy_from_slice(&ring[slot].bytes);
                    partial_disk_block = Some((st.base_block + target_full) as usize);
                }
            }
        }
        if let Some(disk_block) = partial_disk_block {
            write_storage_blocks(disk_block, &partial_copy.bytes)?;
        }
    }
    Ok(())
}

/// Flushes all current `write_pos` bytes across all 3 stripes to storage.
pub fn sync_all() -> Result<(), StorageError> {
    let pos = current_positions();
    flush_up_to(pos)
}

/// Reads a single compact `SavedBlock` payload from `vlog_addr` into `out` and returns `Some(len)`.
/// Checks the in-RAM `ring` window (`~12 MB` across 3 stripes) before issuing a single 4 KB read.
pub fn read_record(vlog_addr: u64, expected_hash: &[u8; 32], out: &mut [u8; 272]) -> Option<usize> {
    if !is_enabled() {
        return None;
    }
    let (stripe, offset) = unpack_vlog_addr(vlog_addr);
    if stripe >= VLOG_STRIPES {
        return None;
    }
    let page_idx = offset / 4096;
    let page_off = (offset & 4095) as usize;
    if page_off + RECORD_HDR_BYTES > 4096 {
        return None;
    }

    // 1. Fast path: check if `page_idx` is still retained in the stripe's in-RAM ring buffer!
    let disk_block: usize;
    {
        let st = STRIPES[stripe].lock();
        if offset >= st.write_pos {
            return None;
        }
        let cur_head_page = st.write_pos / 4096;
        if page_idx >= st.ring_valid_from_page
            && cur_head_page.saturating_sub(page_idx) < (RING_PAGES as u64)
        {
            if let Some(ring) = st.ring.as_deref() {
                let slot = (page_idx as usize) & RING_MASK;
                let b = &ring[slot].bytes;
                let len = b[page_off] as usize;
                if len > 0
                    && len <= MAX_PAYLOAD_BYTES
                    && page_off + RECORD_HDR_BYTES + len <= 4096
                    && b[page_off + 1] == RECORD_MAGIC
                    && b[page_off + 2] == expected_hash[0]
                    && b[page_off + 3] == expected_hash[1]
                {
                    out[..len].copy_from_slice(&b[page_off + 4..page_off + 4 + len]);
                    VLOG_STATS[2].fetch_add(1, Ordering::Relaxed);
                    return Some(len);
                }
            }
        }
        disk_block = (st.base_block + page_idx) as usize;
    }

    // 2. Cold path: single 4 KB NVMe read outside the stripe lock.
    let mut page = AlignedBlock::new();
    read_storage_block(disk_block, &mut page.bytes).ok()?;
    VLOG_STATS[3].fetch_add(1, Ordering::Relaxed);

    let b = &page.bytes;
    let len = b[page_off] as usize;
    if len == 0
        || len > MAX_PAYLOAD_BYTES
        || page_off + RECORD_HDR_BYTES + len > 4096
        || b[page_off + 1] != RECORD_MAGIC
        || b[page_off + 2] != expected_hash[0]
        || b[page_off + 3] != expected_hash[1]
    {
        return None;
    }
    out[..len].copy_from_slice(&b[page_off + 4..page_off + 4 + len]);
    Some(len)
}
