//! Buffer Pool Manager (BPM)
//!
//! In a bare-metal environment without an Operating System (no Linux, no Windows),
//! we don't have access to high-level abstractions like memory-mapped files (mmap)
//! or sophisticated filesystem caches.
//!
//! The BPM provides a middle layer between our storage hardware (e.g., NVMe SSD via U-Boot API)
//! and our high-level data structures (like the B-Tree). It maintains a fixed-size cache
//! of "Frames" in memory to minimize slow hardware I/O.

use crate::storage::StorageContext;
extern crate alloc;
use alloc::vec::Vec;
use alloc::sync::Arc;
use spin::Mutex;

use core::sync::atomic::{AtomicU64, Ordering};
/// Storage profiling (CLINT ticks): [0]=fetches,[1]=fetch ticks (incl. IO),[2]=reads,[3]=read ticks,
/// [4]=writes,[5]=write ticks,[6]=searches,[7]=search ticks,[8]=inserts,[9]=insert ticks
pub static STORAGE_PROF: [AtomicU64; 13] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];

/// The fundamental unit of storage and caching. Matches typical SSD block sizes.
pub const BLOCK_SIZE: usize = 4096;

/// Per-hart Buffer Pool miss attribution: number of misses that went to NVMe, and their
/// total cost in CLINT ticks (victim selection + device read), indexed by hart id.
pub static MISS_N_HART: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
pub static MISS_TICKS_HART: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// A container for a single cached block of data.
pub struct Frame {
    pub data: crate::storage::AlignedBlock,
    pub page_id: Option<usize>,
    pub is_dirty: bool,
    pub in_dirty_list: bool,
    pub ref_bit: bool,
    pub pin_count: u32,
    /// Incremented every time the frame is modified; lets a checkpoint detect pages that were
    /// re-dirtied after its snapshot was taken.
    pub gen: u64,
}

impl Frame {
    pub fn new() -> Self {
        Self {
            data: crate::storage::AlignedBlock::new(),
            page_id: None,
            is_dirty: false,
            in_dirty_list: false,
            ref_bit: false,
            pin_count: 0,
            gen: 0,
        }
    }
}

/// Upper bound on frames per buffer pool in Bank 0 fallback mode.
pub const MAX_FRAMES: usize = 32768;

/// Base physical address of Upper DRAM Bank 1 (`0x1_0000_0000 ..`).
pub const HIGH_DRAM_BASE: usize = crate::soc::HIGH_DRAM_BASE;

/// Target resident 4 KB frames per shard in DRAM Bank 1 (`81,920` on K1 8 GB = `5.00 GB` total).
pub const HIGH_DRAM_TARGET_FRAMES: usize = crate::soc::HIGH_DRAM_TARGET_FRAMES;

/// Maximum 4 KB frames per shard in DRAM Bank 1 (`86,016` on K1 8 GB = `5.25 GB` max).
pub const HIGH_DRAM_MAX_FRAMES: usize = crate::soc::HIGH_DRAM_MAX_FRAMES;

/// Compact 24-byte metadata per frame kept in Bank 0 L2-friendly memory so Clock eviction sweeps
/// and dirty-frame scans do not stride across 4 KB data pages.
#[derive(Clone, Copy)]
pub struct FrameMeta {
    raw_page_id: u32,
    pub pin_count: u32,
    /// Incremented every time the frame is modified; lets a checkpoint detect pages that were
    /// re-dirtied after its snapshot was taken.
    pub gen: u64,
    pub is_dirty: bool,
    pub in_dirty_list: bool,
    pub ref_count: u8,
    /// Set once B-Tree structural & SoA validation has verified this resident frame in RAM.
    pub validated: bool,
}

const _: () = assert!(core::mem::size_of::<FrameMeta>() == 24);

impl FrameMeta {
    pub const fn new() -> Self {
        Self {
            raw_page_id: u32::MAX,
            pin_count: 0,
            gen: 0,
            is_dirty: false,
            in_dirty_list: false,
            ref_count: 0,
            validated: false,
        }
    }

    #[inline]
    pub fn page_id(&self) -> Option<usize> {
        if self.raw_page_id == u32::MAX {
            None
        } else {
            Some(self.raw_page_id as usize)
        }
    }

    #[inline]
    pub fn set_page_id(&mut self, pid: Option<usize>) {
        self.validated = false;
        self.raw_page_id = match pid {
            Some(p) => p as u32,
            None => u32::MAX,
        };
    }
}

/// Two-level page-to-frame table constants:
/// Each leaf chunk maps 1,024 pages (`4,096` bytes = 4 KB slab), and the root directory
/// is pre-allocated at boot with 16,384 slots (covering up to 16M pages = 64 GB per shard,
/// or 1 TB across 16 shards) so runtime page growth never requires a > 4 KB allocation.
const PAGE_CHUNK_SHIFT: usize = 10;
const PAGE_CHUNK_SIZE: usize = 1 << PAGE_CHUNK_SHIFT;
const PAGE_CHUNK_MASK: usize = PAGE_CHUNK_SIZE - 1;
const PAGE_DIR_CAP: usize = 16384;

/// Set when a pool crosses its dirty-frame watermark or grows above `target_frames`; asks Hart 6
/// to snapshot a transaction-consistent WAL checkpoint and hand it to Hart 7 (`WAL_BG`).
pub static NEED_CHECKPOINT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Set when any shard grows close to its hard `max_frames` ceiling or when an 8-shard WAL half
/// approaches its single-batch atomic buffer ceiling while Hart 7's background NVMe flush is still
/// in flight; instructs Hart 6 to synchronously flush an atomic WAL checkpoint before committing
/// the next block batch so `BufferPool` never hits `IoError` and checkpoints never tear.
pub static NEED_URGENT_CHECKPOINT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Soft dirty-page watermark per 8-shard WAL half (`32 MB` per half = `64 MB` across 16 shards).
/// Triggers a non-blocking RAM snapshot handoff to Hart 7 (`Queue 3`) well below `HALF_CHECKPOINT_PAGES`
/// (`12,288` pages / half) so every background checkpoint captures 100% of dirty pages atomically
/// while giving hot B-Tree pages `4×` more coalescing time in the 5.00 GiB Buffer Pool.
pub const HALF_DIRTY_SOFT_WATERMARK: usize = 8192;

/// Hard dirty-page ceiling per 8-shard WAL half (`12,288 - 1,024 = 11,264` pages), leaving 1,024 pages
/// of headroom for the active block batch + `PRE_SNAPSHOT_HOOK` so one atomic `24,576`-page WAL batch
/// always fits every dirty page across all 16 shards without partial/torn commits.
pub const HALF_DIRTY_HARD_LIMIT: usize = 11264;

/// Lock-free per-shard dirty frame count published by each `BufferPool`, used by `wal.rs` and
/// `BufferPool` watermarks without extra shard lock acquisitions.
pub static SHARD_DIRTY_EST: [core::sync::atomic::AtomicUsize; crate::storage::SHARD_COUNT] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; crate::storage::SHARD_COUNT];

/// Lock-free sum of dirty frames across one 8-shard WAL half (`0..8` or `8..16`).
#[inline]
pub fn half_dirty_est(second_half: bool) -> usize {
    let base = if second_half {
        crate::storage::SHARD_COUNT / 2
    } else {
        0
    };
    let mut sum = 0usize;
    for i in 0..(crate::storage::SHARD_COUNT / 2) {
        sum = sum.saturating_add(SHARD_DIRTY_EST[base + i].load(Ordering::Relaxed));
    }
    sum
}

/// Lock-free sum of dirty frames across all 16 ledger shards.
#[inline]
pub fn total_dirty_est() -> usize {
    half_dirty_est(false).saturating_add(half_dirty_est(true))
}

/// A dirty page captured for a WAL checkpoint.
pub struct DirtyPage {
    pub shard: u8,
    pub page_id: usize,
    pub gen: u64,
    /// Absolute block id on the storage device.
    pub home: u64,
}

/// Manages a set of memory frames and handles the movement of data between 
/// storage and memory using O(1) direct page indexing and Clock eviction.
pub struct BufferPool {
    storage: Arc<Mutex<StorageContext>>,
    /// The physical page on disk where this buffer pool's virtual "Page 0" starts.
    pub base_page: usize,
    /// Target number of resident frames before Clock eviction of clean pages begins.
    target_frames: usize,
    /// Hard upper bound on frames in `data_ptr`.
    max_frames: usize,
    /// Base pointer to contiguous `max_frames` 4 KB `AlignedBlock`s (in DRAM Bank 1 or `_owned_data`).
    data_ptr: *mut crate::storage::AlignedBlock,
    /// Backing storage when allocated on the Bank 0 heap (empty when using DRAM Bank 1).
    _owned_data: Vec<crate::storage::AlignedBlock>,
    /// Compact per-frame metadata array in Bank 0 (`len <= max_frames`).
    meta: Vec<FrameMeta>,
    /// Two-level O(1) mapping from `page_id` to `frame_id` (`u32::MAX` when not resident).
    page_to_frame: Vec<Option<alloc::boxed::Box<[u32; PAGE_CHUNK_SIZE]>>>,
    /// Unused frame IDs available in O(1) before running Clock eviction.
    free_list: Vec<usize>,
    /// Frame IDs currently in the dirty tracking list, scanned cyclically via `dirty_cursor`.
    dirty_frames: Vec<usize>,
    /// Exact count of frames with `meta[fid].is_dirty == true`.
    dirty_count: usize,
    /// Cyclic cursor into `dirty_frames` so hot re-dirtied pages never starve cold pages behind them.
    dirty_cursor: usize,
    /// Clock hand index into `meta` for Second-Chance replacement.
    clock_hand: usize,
    /// Optional ledger shard index (`0..SHARD_COUNT`) for lock-free `SHARD_DIRTY_EST` publishing.
    shard_idx: Option<usize>,
    /// When true, this buffer pool addresses the isolated `WALLET_STORAGE_LBA` region and
    /// never touches ledger blocks (`>= STORAGE_BASE_LBA`) or `NEED_CHECKPOINT`.
    is_wallet: bool,
}

// SAFETY: `BufferPool` is exclusively accessed behind its shard `ShardMutex`; `data_ptr` points to
// either a disjoint static DRAM Bank 1 shard region or `_owned_data` owned by this `BufferPool`.
unsafe impl Send for BufferPool {}
unsafe impl Sync for BufferPool {}

pub struct PageGuard {
    bpm: *mut BufferPool,
    data_ptr: *mut [u8; BLOCK_SIZE],
    frame_id: usize,
    is_dirty: bool,
}

impl PageGuard {
    #[inline]
    pub fn data(&self) -> &[u8; BLOCK_SIZE] {
        // SAFETY: `data_ptr` points to a pinned 4 KB `AlignedBlock` in `BufferPool::data_ptr`.
        unsafe { &*self.data_ptr }
    }

    /// Returns a mutable reference to the in-RAM cached frame without marking the page dirty.
    /// Used for deterministic in-RAM cache enrichment (populating the derived `PAGE_FLAG_SOA`
    /// key-head directory on a legacy slotted page loaded from NVMe).
    #[inline]
    pub fn data_cache_mut(&self) -> &mut [u8; BLOCK_SIZE] {
        // SAFETY: Caller holds the shard's `ShardMutex`, granting exclusive access to the frame.
        unsafe { &mut *self.data_ptr }
    }

    #[inline]
    pub fn is_validated(&self) -> bool {
        // SAFETY: Caller holds the shard's `ShardMutex`, granting exclusive access to `BufferPool`.
        unsafe { (*self.bpm).is_frame_validated(self.frame_id) }
    }

    #[inline]
    pub fn mark_validated(&self) {
        // SAFETY: Caller holds the shard's `ShardMutex`, granting exclusive access to `BufferPool`.
        unsafe {
            (*self.bpm).set_frame_validated(self.frame_id, true);
        }
    }

    #[inline]
    pub fn data_mut(&mut self) -> &mut [u8; BLOCK_SIZE] {
        self.is_dirty = true;
        // SAFETY: Caller holds the shard's `ShardMutex`, granting exclusive access to the frame.
        unsafe {
            (*self.bpm).set_frame_validated(self.frame_id, false);
            &mut *self.data_ptr
        }
    }
}

impl Drop for PageGuard {
    fn drop(&mut self) {
        unsafe {
            (*self.bpm).unpin(self.frame_id, self.is_dirty);
        }
    }
}

impl BufferPool {
    /// Creates a `BufferPool` whose 4 KB page buffers live in DRAM Bank 1 (`0x1_0000_0000 ..`),
    /// providing `81,920` target frames (`320 MB`/shard = `5.00 GB` across 16 shards) with zero
    /// Bank 0 page allocations.
    pub fn new_high_dram(
        storage: Arc<Mutex<StorageContext>>,
        shard_index: usize,
        base_page: usize,
    ) -> Self {
        let shard_bytes = HIGH_DRAM_MAX_FRAMES * BLOCK_SIZE;
        let shard_addr = HIGH_DRAM_BASE + shard_index * shard_bytes;
        let data_ptr = shard_addr as *mut crate::storage::AlignedBlock;

        let mut page_to_frame = Vec::with_capacity(PAGE_DIR_CAP);
        for _ in 0..64 {
            page_to_frame.push(Some(alloc::boxed::Box::new([u32::MAX; PAGE_CHUNK_SIZE])));
        }

        if shard_index < crate::storage::SHARD_COUNT {
            SHARD_DIRTY_EST[shard_index].store(0, Ordering::Relaxed);
        }

        Self {
            storage,
            base_page,
            target_frames: HIGH_DRAM_TARGET_FRAMES,
            max_frames: HIGH_DRAM_MAX_FRAMES,
            data_ptr,
            _owned_data: Vec::new(),
            meta: Vec::with_capacity(HIGH_DRAM_MAX_FRAMES),
            page_to_frame,
            free_list: Vec::new(),
            dirty_frames: Vec::with_capacity(8192),
            dirty_count: 0,
            dirty_cursor: 0,
            clock_hand: 0,
            shard_idx: (shard_index < crate::storage::SHARD_COUNT).then_some(shard_index),
            is_wallet: false,
        }
    }

    /// Fallback constructor allocating frame buffers on the Bank 0 heap (used for RAMDisk or if
    /// DRAM Bank 1 is unavailable).
    pub fn new(storage: Arc<Mutex<StorageContext>>, num_frames: usize, base_page: usize) -> Self {
        let max_frames = core::cmp::max(num_frames, 4096);
        let mut owned_data = alloc::vec![crate::storage::AlignedBlock::new(); max_frames];
        let data_ptr = owned_data.as_mut_ptr();

        let mut page_to_frame = Vec::with_capacity(PAGE_DIR_CAP);
        for _ in 0..32 {
            page_to_frame.push(Some(alloc::boxed::Box::new([u32::MAX; PAGE_CHUNK_SIZE])));
        }

        Self {
            storage,
            base_page,
            target_frames: num_frames,
            max_frames,
            data_ptr,
            _owned_data: owned_data,
            meta: Vec::with_capacity(max_frames),
            page_to_frame,
            free_list: Vec::new(),
            dirty_frames: Vec::with_capacity(max_frames),
            dirty_count: 0,
            dirty_cursor: 0,
            clock_hand: 0,
            shard_idx: None,
            is_wallet: false,
        }
    }

    /// Creates a compact Bank 0 `BufferPool` dedicated to the isolated wallet storage region
    /// (`WALLET_STORAGE_LBA`), completely disjoint from the ledger shards and ledger WAL.
    pub fn new_wallet(storage: Arc<Mutex<StorageContext>>, num_frames: usize) -> Self {
        let max_frames = core::cmp::max(num_frames, 16);
        let mut owned_data = alloc::vec![crate::storage::AlignedBlock::new(); max_frames];
        let data_ptr = owned_data.as_mut_ptr();

        let mut page_to_frame = Vec::with_capacity(1);
        page_to_frame.push(Some(alloc::boxed::Box::new([u32::MAX; PAGE_CHUNK_SIZE])));

        Self {
            storage,
            base_page: 0,
            target_frames: max_frames,
            max_frames,
            data_ptr,
            _owned_data: owned_data,
            meta: Vec::with_capacity(max_frames),
            page_to_frame,
            free_list: Vec::new(),
            dirty_frames: Vec::with_capacity(max_frames),
            dirty_count: 0,
            dirty_cursor: 0,
            clock_hand: 0,
            shard_idx: None,
            is_wallet: true,
        }
    }

    /// Associates this `BufferPool` with a global ledger shard (`0..SHARD_COUNT`) so `dirty_count`
    /// updates are mirrored into `SHARD_DIRTY_EST[shard_index]`.
    #[inline]
    pub fn set_shard_index(&mut self, shard_index: usize) {
        if shard_index < crate::storage::SHARD_COUNT {
            self.shard_idx = Some(shard_index);
            SHARD_DIRTY_EST[shard_index].store(self.dirty_count, Ordering::Relaxed);
        }
    }

    #[inline]
    fn publish_dirty_est(&self) {
        if let Some(idx) = self.shard_idx {
            SHARD_DIRTY_EST[idx].store(self.dirty_count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn dirty_count(&self) -> usize {
        self.dirty_count
    }

    #[inline]
    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    #[inline]
    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    #[inline]
    fn urgent_margin(&self) -> usize {
        if self.max_frames > self.target_frames {
            ((self.max_frames - self.target_frames) / 4).clamp(64, 1024)
        } else {
            0
        }
    }

    #[inline]
    pub fn needs_checkpoint_watermark(&self) -> bool {
        let half_exceeded = self
            .shard_idx
            .map(|idx| half_dirty_est(idx >= crate::storage::SHARD_COUNT / 2) >= HALF_DIRTY_SOFT_WATERMARK)
            .unwrap_or(false);
        let dirty_limit = (self.target_frames / 2).clamp(512, HALF_DIRTY_SOFT_WATERMARK);
        half_exceeded || self.dirty_count >= dirty_limit || self.meta.len() > self.target_frames
    }

    #[inline]
    pub fn needs_urgent_checkpoint(&self) -> bool {
        let margin = self.urgent_margin();
        let frame_ceiling =
            margin > 0 && self.meta.len() + margin >= self.max_frames && self.dirty_count > 0;
        let half_hard_busy = self
            .shard_idx
            .map(|idx| {
                half_dirty_est(idx >= crate::storage::SHARD_COUNT / 2) >= HALF_DIRTY_HARD_LIMIT
                    && crate::storage::wal::is_wal_bg_pending()
            })
            .unwrap_or(false);
        frame_ceiling || half_hard_busy
    }

    /// Drops all cached and dirty frames in O(N), resetting this pool to an empty state (used by `BTree::wipe`).
    pub fn reset_all(&mut self) {
        for m in &mut self.meta {
            if let Some(pid) = m.page_id() {
                let dir = pid >> PAGE_CHUNK_SHIFT;
                let off = pid & PAGE_CHUNK_MASK;
                if let Some(Some(chunk)) = self.page_to_frame.get_mut(dir) {
                    chunk[off] = u32::MAX;
                }
            }
        }
        self.meta.clear();
        self.free_list.clear();
        self.dirty_frames.clear();
        self.dirty_count = 0;
        self.dirty_cursor = 0;
        self.clock_hand = 0;
        self.publish_dirty_est();
    }

    #[inline]
    pub fn cached_page_count(&self) -> usize {
        self.meta.len().saturating_sub(self.free_list.len())
    }

    #[inline]
    fn get_page_frame(&self, page_id: usize) -> u32 {
        let dir = page_id >> PAGE_CHUNK_SHIFT;
        let off = page_id & PAGE_CHUNK_MASK;
        if let Some(Some(chunk)) = self.page_to_frame.get(dir) {
            chunk[off]
        } else {
            u32::MAX
        }
    }

    #[inline]
    fn set_page_frame(&mut self, page_id: usize, fid: u32) {
        let dir = page_id >> PAGE_CHUNK_SHIFT;
        let off = page_id & PAGE_CHUNK_MASK;
        if dir >= self.page_to_frame.len() {
            self.page_to_frame.resize_with(dir + 1, || None);
        }
        let chunk = self.page_to_frame[dir]
            .get_or_insert_with(|| alloc::boxed::Box::new([u32::MAX; PAGE_CHUNK_SIZE]));
        chunk[off] = fid;
    }

    /// Retrieves a page from memory or loads it from storage if not present.
    pub fn fetch_page(&mut self, page_id: usize) -> Result<PageGuard, crate::storage::StorageError> {
        let frame_id = self.fetch_frame_id(page_id)?;
        // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
        let data_ptr = unsafe { &raw mut (*self.data_ptr.add(frame_id)).bytes };
        Ok(PageGuard {
            bpm: self as *mut _,
            data_ptr,
            frame_id,
            is_dirty: false,
        })
    }

    #[inline]
    pub fn is_resident(&self, page_id: usize) -> bool {
        self.get_page_frame(page_id) != u32::MAX
    }

    /// Retrieves a page for a sequential scan (`BTree::iter` / `RangeIterator`).
    /// Keeps internal B-Tree nodes pinned with high Clock priority (`4`), while assigning
    /// scanned leaf pages `ref_count = 0` so full-table scans (`FrontierChecker`, `BacklogScan`)
    /// are reclaimed first without evicting hot point-lookup pages (`ref_count = 2`).
    pub fn fetch_page_scan(&mut self, page_id: usize) -> Result<PageGuard, crate::storage::StorageError> {
        let fid = self.get_page_frame(page_id);
        let frame_id = if fid != u32::MAX {
            let frame_id = fid as usize;
            // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
            let is_internal = unsafe {
                let bytes = &(*self.data_ptr.add(frame_id)).bytes;
                let base = bytes.as_ptr();
                crate::storage::prefetch_read(base);
                crate::storage::prefetch_read(base.add(320));
                crate::storage::prefetch_read(base.add(3840));
                page_id == 0 || bytes[0] == 0
            };
            let m = &mut self.meta[frame_id];
            if is_internal && m.ref_count < 4 {
                m.ref_count = 4;
            }
            m.pin_count += 1;
            frame_id
        } else {
            let t0 = crate::clint::mtime();
            let victim_frame_id = self.claim_victim_frame()?;
            let m = &mut self.meta[victim_frame_id];
            m.set_page_id(Some(page_id));
            m.is_dirty = false;
            m.pin_count = 1;

            let tr = crate::clint::mtime();
            // SAFETY: `victim_frame_id < self.meta.len() <= self.max_frames`.
            let buf = unsafe { &mut (*self.data_ptr.add(victim_frame_id)).bytes };
            if self.is_wallet {
                self.storage.lock().read_wallet_block(page_id, buf)?;
            } else if let Some(res) = crate::storage::fast_read_block(page_id + self.base_page, buf) {
                res?;
            } else {
                self.storage.lock().read_block(page_id + self.base_page, buf)?;
            }
            self.meta[victim_frame_id].ref_count = if page_id == 0 || buf[0] == 0 { 4 } else { 0 };
            let now = crate::clint::mtime();
            STORAGE_PROF[0].fetch_add(1, Ordering::Relaxed);
            STORAGE_PROF[1].fetch_add(now - t0, Ordering::Relaxed);
            STORAGE_PROF[2].fetch_add(1, Ordering::Relaxed);
            STORAGE_PROF[3].fetch_add(now - tr, Ordering::Relaxed);
            let hart = crate::storage::current_hart();
            MISS_N_HART[hart].fetch_add(1, Ordering::Relaxed);
            MISS_TICKS_HART[hart].fetch_add(now - t0, Ordering::Relaxed);

            self.set_page_frame(page_id, victim_frame_id as u32);
            victim_frame_id
        };
        // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
        let data_ptr = unsafe { &raw mut (*self.data_ptr.add(frame_id)).bytes };
        Ok(PageGuard {
            bpm: self as *mut _,
            data_ptr,
            frame_id,
            is_dirty: false,
        })
    }

    /// Prefetches a contiguous run of non-resident pages (`start_page_id .. start_page_id + count`)
    /// in a single multi-sector NVMe DMA read (`read_contiguous_into_frames`), assigning scan priority
    /// (`ref_count = 0` for leaf pages, `4` for internal nodes).
    pub fn prefetch_contiguous_scan(&mut self, start_page_id: usize, count: usize) {
        if self.is_wallet || count <= 1 {
            return;
        }
        let max_run = count.min(crate::storage::DMA_BOUNCE_PAGES);
        let mut run_len = 0usize;
        while run_len < max_run {
            if self.get_page_frame(start_page_id + run_len) != u32::MAX {
                break;
            }
            run_len += 1;
        }
        if run_len <= 1 {
            return;
        }

        let t0 = crate::clint::mtime();
        let mut fids = [0usize; crate::storage::DMA_BOUNCE_PAGES];
        let mut ptrs = [core::ptr::null_mut::<[u8; BLOCK_SIZE]>(); crate::storage::DMA_BOUNCE_PAGES];
        let mut claimed = 0usize;
        while claimed < run_len {
            if let Ok(fid) = self.claim_victim_frame() {
                // Temporarily pin while claiming remaining frames in this batch so the Clock hand
                // cannot reclaim an earlier frame from the same batch.
                self.meta[fid].pin_count = 1;
                fids[claimed] = fid;
                // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                ptrs[claimed] = unsafe { &raw mut (*self.data_ptr.add(fid)).bytes };
                claimed += 1;
            } else {
                break;
            }
        }
        if claimed <= 1 {
            for i in 0..claimed {
                let fid = fids[i];
                self.meta[fid].pin_count = 0;
                self.meta[fid].set_page_id(None);
                self.free_list.push(fid);
            }
            return;
        }

        let tr = crate::clint::mtime();
        // SAFETY: Each `ptrs[i]` points to a distinct, valid 4 KB `AlignedBlock` frame in Bank 1.
        let res = unsafe {
            if let Some(r) = crate::storage::fast_read_contiguous_into_frames(
                start_page_id + self.base_page,
                &ptrs[..claimed],
            ) {
                r
            } else {
                self.storage
                    .lock()
                    .read_contiguous_into_frames(start_page_id + self.base_page, &ptrs[..claimed])
            }
        };
        if res.is_err() {
            for i in 0..claimed {
                let fid = fids[i];
                self.meta[fid].pin_count = 0;
                self.meta[fid].set_page_id(None);
                self.free_list.push(fid);
            }
            return;
        }

        for i in 0..claimed {
            let pid = start_page_id + i;
            let fid = fids[i];
            // SAFETY: `ptrs[i]` was populated by `read_contiguous_into_frames`.
            let is_internal = pid == 0 || unsafe { (*ptrs[i])[0] == 0 };
            let m = &mut self.meta[fid];
            m.set_page_id(Some(pid));
            m.is_dirty = false;
            m.pin_count = 0;
            m.ref_count = if is_internal { 4 } else { 0 };
            self.set_page_frame(pid, fid as u32);
        }

        let now = crate::clint::mtime();
        STORAGE_PROF[0].fetch_add(claimed as u64, Ordering::Relaxed);
        STORAGE_PROF[1].fetch_add(now - t0, Ordering::Relaxed);
        STORAGE_PROF[2].fetch_add(1, Ordering::Relaxed);
        STORAGE_PROF[3].fetch_add(now - tr, Ordering::Relaxed);
        let hart = crate::storage::current_hart();
        MISS_N_HART[hart].fetch_add(claimed as u64, Ordering::Relaxed);
        MISS_TICKS_HART[hart].fetch_add(now - t0, Ordering::Relaxed);
    }

    /// Prefetches a batch of non-contiguous non-resident `page_id`s in `QD <= 63` multi-command
    /// NVMe scatter bursts (`fast_read_scatter_frames`), turning serial `~108 µs` `QD=1` page
    /// misses during `FlushWrites` / `PrefetchReads` into overlapped multi-channel NAND reads.
    ///
    /// Returns `true` if at least one newly loaded page was an internal B-Tree routing node
    /// (`bytes[0] == 0`), signaling `BTree::prefetch_keys_iter` to run another in-RAM resolution
    /// pass to prefetch the child/leaf level underneath it.
    pub fn prefetch_pages_batch(&mut self, pids: &mut [usize]) -> bool {
        if self.is_wallet || pids.is_empty() {
            return false;
        }
        pids.sort_unstable();
        let mut unique_len = 0usize;
        for i in 0..pids.len() {
            let pid = pids[i];
            if (unique_len == 0 || pids[unique_len - 1] != pid)
                && self.get_page_frame(pid) == u32::MAX
            {
                pids[unique_len] = pid;
                unique_len += 1;
            }
        }
        if unique_len == 0 {
            return false;
        }
        // Cap per-call prefetch volume to half of `target_frames` (40,960 in High DRAM, so
        // unconstrained for normal `<= 128`-page batches, while preventing self-eviction on tiny
        // unit-test pools).
        let max_batch = (self.target_frames / 2).max(1);
        let non_resident = &pids[..unique_len.min(max_batch)];
        let mut fids = [0usize; crate::storage::MAX_SCATTER_BATCH];
        let mut reqs: [(usize, *mut [u8; BLOCK_SIZE]); crate::storage::MAX_SCATTER_BATCH] =
            [(0, core::ptr::null_mut()); crate::storage::MAX_SCATTER_BATCH];
        let mut loaded_internal = false;

        let mut off = 0usize;
        while off < non_resident.len() {
            let want = (non_resident.len() - off).min(crate::storage::MAX_SCATTER_BATCH);
            let t0 = crate::clint::mtime();
            let mut claimed = 0usize;
            while claimed < want {
                if let Ok(fid) = self.claim_victim_frame() {
                    // Pin temporarily so subsequent `claim_victim_frame()` calls in this chunk
                    // cannot reclaim an earlier frame from the same chunk.
                    self.meta[fid].pin_count = 1;
                    fids[claimed] = fid;
                    let pid = non_resident[off + claimed];
                    // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                    let ptr = unsafe { &raw mut (*self.data_ptr.add(fid)).bytes };
                    reqs[claimed] = (pid + self.base_page, ptr);
                    claimed += 1;
                } else {
                    break;
                }
            }
            if claimed == 0 {
                break;
            }

            let tr = crate::clint::mtime();
            // SAFETY: Each `reqs[k].1` points to a distinct, valid 4 KB `AlignedBlock` frame.
            let io_res = unsafe {
                if let Some(r) = crate::storage::fast_read_scatter_frames(&reqs[..claimed]) {
                    r
                } else {
                    let mut guard = self.storage.lock();
                    let mut ok = Ok(());
                    for &(blk_id, ptr) in &reqs[..claimed] {
                        if let Err(e) = guard.read_block(blk_id, &mut *ptr) {
                            ok = Err(e);
                            break;
                        }
                    }
                    ok
                }
            };

            if io_res.is_err() {
                for k in 0..claimed {
                    let fid = fids[k];
                    self.meta[fid].pin_count = 0;
                    self.meta[fid].set_page_id(None);
                    self.free_list.push(fid);
                }
                break;
            }

            for k in 0..claimed {
                let pid = non_resident[off + k];
                let fid = fids[k];
                // SAFETY: `reqs[k].1` was populated by the scatter read above.
                let bytes = unsafe { &*reqs[k].1 };
                if bytes[0] == 0 {
                    loaded_internal = true;
                }
                let prio = Self::page_priority(pid, bytes);
                let m = &mut self.meta[fid];
                m.set_page_id(Some(pid));
                m.is_dirty = false;
                m.pin_count = 0;
                m.ref_count = prio;
                self.set_page_frame(pid, fid as u32);
            }

            let now = crate::clint::mtime();
            STORAGE_PROF[0].fetch_add(claimed as u64, Ordering::Relaxed);
            STORAGE_PROF[1].fetch_add(now - t0, Ordering::Relaxed);
            STORAGE_PROF[2].fetch_add(claimed as u64, Ordering::Relaxed);
            STORAGE_PROF[3].fetch_add(now - tr, Ordering::Relaxed);
            let hart = crate::storage::current_hart();
            MISS_N_HART[hart].fetch_add(claimed as u64, Ordering::Relaxed);
            MISS_TICKS_HART[hart].fetch_add(now - t0, Ordering::Relaxed);

            off += claimed;
            if claimed < want {
                break;
            }
        }
        loaded_internal
    }

    /// Allocates or pins a frame for a newly allocated `page_id` without reading uninitialized
    /// disk sectors from NVMe, since the caller will immediately overwrite the 4 KB page.
    pub fn new_page(&mut self, page_id: usize) -> Result<PageGuard, crate::storage::StorageError> {
        let fid = self.get_page_frame(page_id);
        let frame_id = if fid != u32::MAX {
            let frame_id = fid as usize;
            let m = &mut self.meta[frame_id];
            m.validated = false;
            m.pin_count += 1;
            // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
            unsafe {
                (*self.data_ptr.add(frame_id)).bytes.fill(0);
            }
            frame_id
        } else {
            let victim_frame_id = self.claim_victim_frame()?;
            let m = &mut self.meta[victim_frame_id];
            m.set_page_id(Some(page_id));
            m.is_dirty = false;
            m.ref_count = 1;
            m.pin_count = 1;
            // SAFETY: `victim_frame_id < self.meta.len() <= self.max_frames`.
            unsafe {
                (*self.data_ptr.add(victim_frame_id)).bytes.fill(0);
            }
            self.set_page_frame(page_id, victim_frame_id as u32);
            victim_frame_id
        };
        // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
        let data_ptr = unsafe { &raw mut (*self.data_ptr.add(frame_id)).bytes };
        Ok(PageGuard {
            bpm: self as *mut _,
            data_ptr,
            frame_id,
            is_dirty: true,
        })
    }

    #[inline(always)]
    fn page_priority(page_id: usize, bytes: &[u8; BLOCK_SIZE]) -> u8 {
        if page_id == 0 || bytes[0] == 0 {
            // Shard metadata (page 0) or internal B-Tree routing node (`is_leaf == 0`)
            4
        } else {
            let num_keys = u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
            let table_id = if num_keys > 0 {
                let cell_off = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
                if cell_off + 3 < BLOCK_SIZE {
                    bytes[cell_off + 3]
                } else {
                    0
                }
            } else {
                0
            };
            if matches!(table_id, 1 | 3 | 7 | 11 | 12) {
                // Hot Account (1), ConfirmationHeight (3), Pending (7), Version (11), or RepWeight (12) leaf
                2
            } else {
                // Cold Block/Successor (2), Pruned (5), Peer (6), FinalVote (8), or OnlineWeight (9) leaf
                1
            }
        }
    }

    #[inline]
    pub fn peek_resident_page(&self, page_id: usize) -> Option<&[u8; BLOCK_SIZE]> {
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            // SAFETY: `fid` is a valid resident frame index `< self.max_frames`, and caller holds `&self`
            // behind the shard's `ShardMutex`.
            Some(unsafe { &(*self.data_ptr.add(fid as usize)).bytes })
        } else {
            None
        }
    }

    /// Returns a reference to a resident page and refreshes `ref_count = 4` if it is a metadata or
    /// internal B-Tree routing node (`page_id == 0 || bytes[0] == 0`), ensuring subsequent batch
    /// leaf prefetches never evict the internal routing nodes just traversed.
    #[inline]
    pub fn peek_and_touch_internal(&mut self, page_id: usize) -> Option<&[u8; BLOCK_SIZE]> {
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            let frame_id = fid as usize;
            // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
            let bytes = unsafe { &(*self.data_ptr.add(frame_id)).bytes };
            if (page_id == 0 || bytes[0] == 0) && self.meta[frame_id].ref_count < 4 {
                self.meta[frame_id].ref_count = 4;
            }
            Some(bytes)
        } else {
            None
        }
    }

    #[inline]
    pub fn prefetch_page(&self, page_id: usize) {
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            // SAFETY: `fid` is a valid resident frame index `< self.max_frames`.
            unsafe {
                let base = (*self.data_ptr.add(fid as usize)).bytes.as_ptr();
                crate::storage::prefetch_read(base);
                crate::storage::prefetch_read(base.add(128));
                crate::storage::prefetch_read(base.add(3840));
            }
        }
    }

    #[inline]
    pub fn prefetch_page_write(&self, page_id: usize) {
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            // SAFETY: `fid` is a valid resident frame index `< self.max_frames`.
            unsafe {
                let bytes = &(*self.data_ptr.add(fid as usize)).bytes;
                let base = bytes.as_ptr();
                crate::storage::prefetch_write(base);
                crate::storage::prefetch_write(base.add(128));
                let fe = (u16::from_le_bytes([bytes[3], bytes[4]]) as usize)
                    .saturating_sub(256)
                    .min(BLOCK_SIZE - 64);
                crate::storage::prefetch_write(base.add(fe));
            }
        }
    }

    #[inline]
    fn fetch_frame_id(&mut self, page_id: usize) -> Result<usize, crate::storage::StorageError> {
        // Fast O(1) cache hit path (no BTreeMap lookup, no linear LRU scan, no MMIO timer read)
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            let frame_id = fid as usize;
            // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
            let prio = unsafe {
                let bytes = &(*self.data_ptr.add(frame_id)).bytes;
                let base = bytes.as_ptr();
                crate::storage::prefetch_read(base);
                crate::storage::prefetch_read(base.add(320));
                crate::storage::prefetch_read(base.add(3840));
                Self::page_priority(page_id, bytes)
            };
            let m = &mut self.meta[frame_id];
            if m.ref_count < prio {
                m.ref_count = prio;
            }
            m.pin_count += 1;
            return Ok(frame_id);
        }
        self.fetch_frame_id_miss(page_id)
    }

    fn claim_victim_frame(&mut self) -> Result<usize, crate::storage::StorageError> {
        if let Some(fid) = self.free_list.pop() {
            Ok(fid)
        } else if self.meta.len() < self.target_frames {
            let fid = self.meta.len();
            self.meta.push(FrameMeta::new());
            Ok(fid)
        } else {
            let n = self.meta.len();
            let mut found = None;
            // O(1) fast-skip when every resident frame is dirty (`dirty_count >= n`), avoiding
            // a futile 300k+ iteration Clock sweep while holding the shard spinlock.
            if self.dirty_count < n && n > 0 {
                let mut saw_clean_unpinned = false;
                // Max priority is `4`, so 5 revolutions guarantees any clean unpinned frame
                // (`4 -> 3 -> 2 -> 1 -> 0 -> claim`) is reclaimed. If revolution 0 sees zero
                // clean unpinned frames (all clean frames are currently pinned), exit early.
                for step in 0..(n * 5) {
                    let idx = self.clock_hand % n;
                    self.clock_hand = (self.clock_hand + 1) % n;
                    let m = &mut self.meta[idx];
                    if m.pin_count == 0 && !m.is_dirty {
                        saw_clean_unpinned = true;
                        if m.ref_count > 0 {
                            m.ref_count -= 1;
                        } else {
                            found = Some(idx);
                            break;
                        }
                    }
                    if step + 1 == n && !saw_clean_unpinned {
                        break;
                    }
                }
            }
            if let Some(fid) = found {
                if let Some(old_pid) = self.meta[fid].page_id() {
                    self.set_page_frame(old_pid, u32::MAX);
                }
                Ok(fid)
            } else {
                if self.meta.len() >= self.max_frames {
                    return Err(crate::storage::StorageError::IoError);
                }
                let fid = self.meta.len();
                self.meta.push(FrameMeta::new());
                if !self.is_wallet {
                    NEED_CHECKPOINT.store(true, Ordering::Relaxed);
                    if self.needs_urgent_checkpoint() {
                        NEED_URGENT_CHECKPOINT.store(true, Ordering::Release);
                    }
                }
                Ok(fid)
            }
        }
    }

    fn fetch_frame_id_miss(&mut self, page_id: usize) -> Result<usize, crate::storage::StorageError> {
        let t0 = crate::clint::mtime();
        let victim_frame_id = self.claim_victim_frame()?;

        let m = &mut self.meta[victim_frame_id];
        m.set_page_id(Some(page_id));
        m.is_dirty = false;
        m.pin_count = 1;

        let tr = crate::clint::mtime();
        // SAFETY: `victim_frame_id < self.meta.len() <= self.max_frames`.
        let buf = unsafe { &mut (*self.data_ptr.add(victim_frame_id)).bytes };
        if self.is_wallet {
            self.storage.lock().read_wallet_block(page_id, buf)?;
        } else if let Some(res) = crate::storage::fast_read_block(page_id + self.base_page, buf) {
            res?;
        } else {
            self.storage.lock().read_block(page_id + self.base_page, buf)?;
        }
        let prio = Self::page_priority(page_id, buf);
        self.meta[victim_frame_id].ref_count = prio;
        let now = crate::clint::mtime();
        STORAGE_PROF[0].fetch_add(1, Ordering::Relaxed);
        STORAGE_PROF[1].fetch_add(now - t0, Ordering::Relaxed);
        STORAGE_PROF[2].fetch_add(1, Ordering::Relaxed);
        STORAGE_PROF[3].fetch_add(now - tr, Ordering::Relaxed);
        let hart = crate::storage::current_hart();
        MISS_N_HART[hart].fetch_add(1, Ordering::Relaxed);
        MISS_TICKS_HART[hart].fetch_add(now - t0, Ordering::Relaxed);

        self.set_page_frame(page_id, victim_frame_id as u32);
        Ok(victim_frame_id)
    }

    #[inline]
    fn unpin(&mut self, frame_id: usize, is_dirty: bool) {
        let prio = if is_dirty {
            let pid = self.meta[frame_id].raw_page_id as usize;
            // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
            let bytes = unsafe { &(*self.data_ptr.add(frame_id)).bytes };
            Self::page_priority(pid, bytes)
        } else {
            0
        };
        let mut became_dirty = false;
        let mut push_dirty_list = false;
        {
            let m = &mut self.meta[frame_id];
            if m.pin_count > 0 {
                m.pin_count -= 1;
            }
            if is_dirty {
                if m.ref_count < prio {
                    m.ref_count = prio;
                }
                if !m.is_dirty {
                    m.is_dirty = true;
                    became_dirty = true;
                }
                m.gen = m.gen.wrapping_add(1);
                if !m.in_dirty_list {
                    m.in_dirty_list = true;
                    push_dirty_list = true;
                }
            }
        }
        if push_dirty_list {
            self.dirty_frames.push(frame_id);
        }
        if became_dirty {
            self.dirty_count += 1;
            self.publish_dirty_est();
            if !self.is_wallet {
                if self.needs_checkpoint_watermark() {
                    NEED_CHECKPOINT.store(true, Ordering::Relaxed);
                }
                if self.needs_urgent_checkpoint() {
                    NEED_URGENT_CHECKPOINT.store(true, Ordering::Release);
                }
            }
        }
    }

    #[inline]
    pub fn dirty_frame_ids(&self) -> &[usize] {
        &self.dirty_frames
    }

    /// Collects up to `max_take` dirty `(page_id, frame_id, gen)` entries starting from
    /// `self.dirty_cursor` (wrapping around `self.dirty_frames`) so hot pages re-dirtied during
    /// async NVMe I/O never starve cold pages behind them. When `self.dirty_count > max_take`
    /// (a partial batch), leaf pages (`pid > 0 && bytes[0] != 0`) are selected ahead of internal
    /// routing nodes and `Page 0` (`MetaData`) so newly allocated child pages land on NVMe before
    /// parent pointers if a flush spans multiple passes.
    pub fn collect_dirty_batch(
        &mut self,
        max_take: usize,
        out: &mut Vec<(usize, usize, u64)>,
    ) -> bool {
        out.clear();
        let len = self.dirty_frames.len();
        if len == 0 || self.dirty_count == 0 || max_take == 0 {
            return self.dirty_count > 0;
        }
        let start = self.dirty_cursor % len;
        if self.dirty_count <= max_take {
            for step in 0..len {
                let fid = self.dirty_frames[(start + step) % len];
                let m = &self.meta[fid];
                if m.is_dirty {
                    if let Some(pid) = m.page_id() {
                        out.push((pid, fid, m.gen));
                    }
                }
            }
            self.dirty_cursor = 0;
            return false;
        }

        // Partial batch (`dirty_count > max_take`): collect dirty leaf pages first.
        let mut scanned = 0usize;
        let mut deferred_routing = false;
        while scanned < len && out.len() < max_take {
            let idx = (start + scanned) % len;
            scanned += 1;
            let fid = self.dirty_frames[idx];
            let m = &self.meta[fid];
            if m.is_dirty {
                if let Some(pid) = m.page_id() {
                    // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                    let b0 = unsafe { (*self.data_ptr.add(fid)).bytes[0] };
                    if pid != 0 && b0 != 0 {
                        out.push((pid, fid, m.gen));
                    } else {
                        deferred_routing = true;
                    }
                }
            }
        }
        // If fewer than `max_take` dirty leaf pages existed, fill remaining quota with internal
        // routing nodes (`pid != 0`) first and `Page 0` (`MetaData`) last.
        if deferred_routing && out.len() < max_take {
            for step in 0..len {
                if out.len() >= max_take {
                    break;
                }
                let fid = self.dirty_frames[(start + step) % len];
                let m = &self.meta[fid];
                if m.is_dirty {
                    if let Some(pid) = m.page_id() {
                        // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                        let b0 = unsafe { (*self.data_ptr.add(fid)).bytes[0] };
                        if pid != 0 && b0 == 0 {
                            out.push((pid, fid, m.gen));
                        }
                    }
                }
            }
            if out.len() < max_take {
                for step in 0..len {
                    if out.len() >= max_take {
                        break;
                    }
                    let fid = self.dirty_frames[(start + step) % len];
                    let m = &self.meta[fid];
                    if m.is_dirty && m.page_id() == Some(0) {
                        out.push((0, fid, m.gen));
                        break;
                    }
                }
            }
        }
        self.dirty_cursor = (start + scanned) % len;
        self.dirty_count > out.len()
    }

    #[inline]
    pub fn frame_meta(&self, frame_id: usize) -> &FrameMeta {
        &self.meta[frame_id]
    }

    #[inline]
    fn is_frame_validated(&self, frame_id: usize) -> bool {
        self.meta[frame_id].validated
    }

    #[inline]
    fn set_frame_validated(&mut self, frame_id: usize, val: bool) {
        self.meta[frame_id].validated = val;
    }

    #[inline]
    pub fn frame_data(&self, frame_id: usize) -> &crate::storage::AlignedBlock {
        // SAFETY: `frame_id < self.meta.len() <= self.max_frames`.
        unsafe { &*self.data_ptr.add(frame_id) }
    }

    #[inline]
    pub fn base_page(&self) -> usize {
        self.base_page
    }

    /// Copies every dirty frame (page id, generation, home block, data) for a WAL checkpoint.
    /// The caller must hold the shard lock so the snapshot is internally consistent.
    pub fn snapshot_dirty(
        &self,
        shard: u8,
        entries: &mut Vec<DirtyPage>,
        data: &mut Vec<crate::storage::AlignedBlock>,
    ) {
        for &fid in &self.dirty_frames {
            let m = &self.meta[fid];
            if m.is_dirty {
                if let Some(pid) = m.page_id() {
                    entries.push(DirtyPage {
                        shard,
                        page_id: pid,
                        gen: m.gen,
                        home: (pid + self.base_page) as u64,
                    });
                    data.push(*self.frame_data(fid));
                }
            }
        }
    }

    /// Marks a page clean after a checkpoint persisted it, unless it was modified again since.
    #[inline]
    pub fn mark_clean(&mut self, page_id: usize, gen: u64) {
        let fid = self.get_page_frame(page_id);
        if fid != u32::MAX {
            let m = &mut self.meta[fid as usize];
            if m.is_dirty && m.gen == gen {
                m.is_dirty = false;
                self.dirty_count = self.dirty_count.saturating_sub(1);
                self.publish_dirty_est();
            }
        }
    }

    /// Reclaims any excess clean, unpinned frames above `target_frames` and compacts cleaned
    /// entries out of `dirty_frames` while preserving `dirty_cursor` continuity.
    pub fn trim_excess(&mut self) {
        let cursor_before = self.dirty_cursor;
        let mut idx = 0usize;
        let mut removed_before_cursor = 0usize;
        {
            let meta = &mut self.meta;
            self.dirty_frames.retain(|&fid| {
                let keep = if meta[fid].is_dirty {
                    true
                } else {
                    meta[fid].in_dirty_list = false;
                    false
                };
                if !keep && idx < cursor_before {
                    removed_before_cursor += 1;
                }
                idx += 1;
                keep
            });
        }
        self.dirty_cursor = if self.dirty_frames.is_empty() {
            0
        } else {
            cursor_before.saturating_sub(removed_before_cursor) % self.dirty_frames.len()
        };
        while self.meta.len() > self.target_frames {
            let fid = self.meta.len() - 1;
            let m = &self.meta[fid];
            if m.pin_count != 0 || m.is_dirty || m.in_dirty_list {
                break;
            }
            if let Some(old_pid) = m.page_id() {
                self.set_page_frame(old_pid, u32::MAX);
            }
            self.free_list.retain(|&id| id != fid);
            self.meta.pop();
        }
    }

    /// Persists all dirty frames to the storage device.
    /// For the isolated wallet pool (`self.is_wallet`), writes through the atomic wallet redo
    /// journal in `WALLET_STORAGE_LBA`. For ledger shards, used only during init/wipe before WAL.
    pub fn flush_all(&mut self) -> Result<(), crate::storage::StorageError> {
        let mut storage_guard = self.storage.lock();

        if self.is_wallet {
            let mut batch: Vec<(usize, &[u8; BLOCK_SIZE])> = Vec::with_capacity(self.dirty_frames.len());
            for &fid in &self.dirty_frames {
                let m = &self.meta[fid];
                if m.is_dirty {
                    if let Some(pid) = m.page_id() {
                        // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                        let bytes = unsafe { &(*self.data_ptr.add(fid)).bytes };
                        batch.push((pid, bytes));
                    }
                }
            }
            if !batch.is_empty() {
                storage_guard.flush_wallet_dirty_pages(&mut batch)?;
            }
            for &fid in &self.dirty_frames {
                let m = &mut self.meta[fid];
                m.is_dirty = false;
                m.in_dirty_list = false;
            }
            self.dirty_frames.clear();
            self.dirty_count = 0;
            self.dirty_cursor = 0;
            return Ok(());
        }

        for &fid in &self.dirty_frames {
            let m = &mut self.meta[fid];
            if m.is_dirty {
                if let Some(pid) = m.page_id() {
                    // SAFETY: `fid < self.meta.len() <= self.max_frames`.
                    let bytes = unsafe { &(*self.data_ptr.add(fid)).bytes };
                    storage_guard.write_block(pid + self.base_page, bytes)?;
                    m.is_dirty = false;
                }
            }
            m.in_dirty_list = false;
        }
        self.dirty_frames.clear();
        self.dirty_count = 0;
        self.dirty_cursor = 0;
        self.publish_dirty_est();
        Ok(())
    }

    pub fn fetch_page_read_only(&mut self, page_id: usize) -> Result<PageGuard, crate::storage::StorageError> {
        self.fetch_page(page_id)
    }
}
