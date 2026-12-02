//! Write-ahead log: atomic, batched, sequential persistence of the 16 B-tree shards.
//!
//! Problem solved: the shards used to be flushed independently (and dirty pages were written at
//! eviction time), so a power loss could persist an account head without the block it points to.
//!
//! Design (see also `BufferPool`, which never writes dirty pages on its own any more):
//! 1. A *checkpoint* (called by the single ledger writer between block batches, so the cut is
//!    transaction-consistent) copies every dirty page of every shard.
//! 2. The copies are appended to the WAL as one batch:
//!    `[descriptor pages][data pages][commit page]`. The commit page carries a checksum over all
//!    other pages, so a torn batch is detected and ignored.
//! 3. Only after the batch is durable are the pages written to their home locations (sorted by
//!    address) and marked clean.
//! 4. Recovery re-applies the newest valid batch (idempotent). Everything older was already fully
//!    applied before the newer batch was started.
//!
//! The WAL is two areas used alternately; writes are strictly sequential inside an area. Batches
//! carry the device *epoch* from the header page; the epoch is bumped on every boot, which
//! invalidates all old batches at once (so direct writes after recovery can never be undone by a
//! stale replay). Sequence numbers must be consecutive inside an area, which stops the scan at
//! remnants of older batches that a shorter new batch did not overwrite.

use super::{bpm::DirtyPage, AlignedBlock, StorageContext, StorageError, GLOBAL_STORAGE, SHARDS, SHARD_COUNT};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

static PRE_SNAPSHOT_HOOK: AtomicUsize = AtomicUsize::new(0);
static PRE_COMMIT_HOOK: AtomicUsize = AtomicUsize::new(0);
static WAL_B_ONLINE: AtomicBool = AtomicBool::new(false);
static WAL_B_JOB_PTR: AtomicUsize = AtomicUsize::new(0);
static WAL_B_JOB_DONE: AtomicBool = AtomicBool::new(false);
static WAL_BG_ONLINE: AtomicBool = AtomicBool::new(false);
static WAL_BG_DEDICATED: AtomicBool = AtomicBool::new(false);
static WAL_BG_PENDING: AtomicBool = AtomicBool::new(false);
static WAL_MORE_DIRTY: AtomicBool = AtomicBool::new(false);
static WAL_FAIR_ROT: AtomicUsize = AtomicUsize::new(0);

const HALF_SHARDS: usize = SHARD_COUNT / 2;

/// 4096-byte page-aligned contiguous array of `AlignedBlock`s so NVMe `write_sectors`,
/// `write_4k_scatter`, and `write_block_4k_fua` always take the zero-copy PRP1/PRP2 DMA path
/// (`(addr & 4095) == 0`) without `.bss` bounce-buffer `memcpy`.
struct PageAlignedVec {
    ptr: *mut AlignedBlock,
    len: usize,
    cap: usize,
}

// SAFETY: `PageAlignedVec` exclusively owns its heap allocation (`ptr..ptr + cap`) and has
// identical thread-safety semantics to `Vec<AlignedBlock>`.
unsafe impl Send for PageAlignedVec {}

impl PageAlignedVec {
    const fn new() -> Self {
        Self {
            ptr: core::ptr::NonNull::dangling().as_ptr(),
            len: 0,
            cap: 0,
        }
    }

    fn with_zeroed(count: usize) -> Self {
        if count == 0 {
            return Self::new();
        }
        let layout = alloc::alloc::Layout::from_size_align(count * 4096, 4096)
            .expect("valid PageAlignedVec layout");
        // SAFETY: `count > 0`, `AlignedBlock` is `[u8; 4096]` valid when zeroed.
        let ptr = unsafe {
            let raw = alloc::alloc::alloc_zeroed(layout) as *mut AlignedBlock;
            if raw.is_null() {
                alloc::alloc::handle_alloc_error(layout);
            }
            raw
        };
        Self {
            ptr,
            len: count,
            cap: count,
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.cap
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
    }

    fn reserve_exact(&mut self, additional: usize) {
        let needed = self.len.saturating_add(additional);
        if needed <= self.cap {
            return;
        }
        let new_layout = alloc::alloc::Layout::from_size_align(needed * 4096, 4096)
            .expect("valid PageAlignedVec reserve layout");
        // SAFETY: Allocates `needed * 4096` bytes at 4096-byte alignment, copies `self.len`
        // initialized blocks, and frees any prior allocation with its exact original layout.
        unsafe {
            let new_ptr = alloc::alloc::alloc(new_layout) as *mut AlignedBlock;
            if new_ptr.is_null() {
                alloc::alloc::handle_alloc_error(new_layout);
            }
            if self.len > 0 {
                core::ptr::copy_nonoverlapping(self.ptr, new_ptr, self.len);
            }
            if self.cap > 0 {
                let old_layout =
                    alloc::alloc::Layout::from_size_align_unchecked(self.cap * 4096, 4096);
                alloc::alloc::dealloc(self.ptr as *mut u8, old_layout);
            }
            self.ptr = new_ptr;
            self.cap = needed;
        }
    }

    #[inline]
    fn push(&mut self, block: &AlignedBlock) {
        if self.len == self.cap {
            let grow = self.cap.max(64);
            self.reserve_exact(grow);
        }
        // SAFETY: `self.len < self.cap` is guaranteed after `reserve_exact`.
        unsafe {
            core::ptr::copy_nonoverlapping(block as *const AlignedBlock, self.ptr.add(self.len), 1);
        }
        self.len += 1;
    }
}

impl core::ops::Deref for PageAlignedVec {
    type Target = [AlignedBlock];
    #[inline]
    fn deref(&self) -> &Self::Target {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `0..self.len` elements are initialized `AlignedBlock`s.
            unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl core::ops::DerefMut for PageAlignedVec {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        if self.len == 0 {
            &mut []
        } else {
            // SAFETY: `0..self.len` elements are initialized `AlignedBlock`s exclusively borrowed.
            unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }
}

impl Default for PageAlignedVec {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PageAlignedVec {
    fn drop(&mut self) {
        if self.cap > 0 {
            // SAFETY: `self.ptr` was allocated with `from_size_align(self.cap * 4096, 4096)`.
            unsafe {
                let layout =
                    alloc::alloc::Layout::from_size_align_unchecked(self.cap * 4096, 4096);
                alloc::alloc::dealloc(self.ptr as *mut u8, layout);
            }
        }
    }
}

enum WalBJob {
    Snapshot {
        max_pages_b: usize,
        rot_b: usize,
        entries_b: *mut Vec<DirtyPage>,
        data_b: *mut PageAlignedVec,
        scratch_b: *mut Vec<(usize, usize, u64)>,
        more_dirty_b: *mut bool,
    },
    Clean {
        entries_b: *const [DirtyPage],
    },
}

/// Marks Hart 5 (`Ledger-B`, WAL segments 32..64) as online so checkpoints snapshot and clean
/// Shards 32..64 in parallel with Hart 6 / Hart 7 (WAL segments 0..32).
pub fn set_wal_b_online(online: bool) {
    WAL_B_ONLINE.store(online, Ordering::Release);
}

/// Marks Hart 7 (`Ledger-C+WAL`) or a dedicated A100 helper hart (`Hart 14`) as online so
/// `checkpoint_nonblocking()` hands off transaction-consistent RAM snapshots for background NVMe DMA.
pub fn set_wal_bg_online(online: bool) {
    WAL_BG_ONLINE.store(online, Ordering::Release);
}

/// Marks background WAL persistence as running on a dedicated hart outside `Cluster 1` (`Hart 14`),
/// so `Hart 7` (`Ledger-C`) remains available for 3-stripe B-Tree work even while `WAL_BG_PENDING` is true.
pub fn set_wal_bg_dedicated_hart(dedicated: bool) {
    WAL_BG_DEDICATED.store(dedicated, Ordering::Release);
}

/// Returns `true` if a snapshotted WAL batch is waiting to be flushed to NVMe.
#[inline]
pub fn is_wal_bg_pending() -> bool {
    WAL_BG_PENDING.load(Ordering::Acquire)
}

/// Returns `true` only when background WAL flushing shares `Hart 7` (`Ledger-C`) and is currently pending.
#[inline]
pub fn is_wal_bg_blocking_ledger_c() -> bool {
    WAL_BG_PENDING.load(Ordering::Acquire) && !WAL_BG_DEDICATED.load(Ordering::Relaxed)
}

/// Returns `true` if the last non-blocking checkpoint reached `MAX_CHECKPOINT_PAGES` and left
/// cleanable dirty pages in upper shards to drain once the block-processor burst subsides.
#[inline]
pub fn has_more_dirty() -> bool {
    WAL_MORE_DIRTY.load(Ordering::Relaxed)
}

/// Computes max-min fair water-filling dirty-page quotas across `start_shard..end_shard` (up to 32
/// shards) on the stack with zero heap allocations. Guarantees that heavy lower-numbered shards
/// (`0`, `32`) can never starve upper shards (`1..31`, `33..63`), gives urgent overflowing shards
/// (`SHARD_URGENT`) an immediate single-pass relief floor up to `1,024` pages, and allows light
/// shards to donate unused capacity so the full `max_pages` WAL batch is utilized.
#[inline]
fn compute_fair_caps(
    start_shard: usize,
    end_shard: usize,
    max_pages: usize,
    rot: usize,
) -> [usize; HALF_SHARDS] {
    let count = (end_shard - start_shard).min(HALF_SHARDS);
    if count == 0 || max_pages == 0 {
        return [0; HALF_SHARDS];
    }
    let mut est = [0usize; HALF_SHARDS];
    let mut urgent = [false; HALF_SHARDS];
    let mut urgent_n = 0usize;
    let mut total_est = 0usize;
    for k in 0..count {
        let s = start_shard + k;
        let d = super::bpm::SHARD_DIRTY_EST[s].load(Ordering::Relaxed);
        est[k] = d;
        total_est = total_est.saturating_add(d);
        if d > 0 && super::bpm::SHARD_URGENT[s].load(Ordering::Relaxed) {
            urgent[k] = true;
            urgent_n += 1;
        }
    }
    // Fallback for unit-test BufferPools that did not register `set_shard_index`.
    if total_est == 0 {
        for k in 0..count {
            let s = start_shard + k;
            let guard = SHARDS[s].lock();
            if let Some(db) = guard.as_ref() {
                est[k] = db.bpm.dirty_count();
                total_est = total_est.saturating_add(est[k]);
                if est[k] > 0 && db.bpm.needs_urgent_checkpoint() {
                    urgent[k] = true;
                    urgent_n += 1;
                }
            }
        }
    }
    if total_est <= max_pages {
        return [max_pages; HALF_SHARDS];
    }

    let mut caps = [0usize; HALF_SHARDS];
    let mut active = [false; HALF_SHARDS];
    let mut active_n = 0usize;
    let mut rem = max_pages;

    // Priority relief for any shard approaching K3's 1,024-frame overflow ceiling so a single
    // `checkpoint_urgent()` pass restores full clean-frame headroom.
    if urgent_n > 0 {
        let urgent_pool = (max_pages / 2).max(1);
        let urgent_each = (urgent_pool / urgent_n).clamp(1, 1024);
        for k in 0..count {
            if urgent[k] && rem > 0 {
                let take = est[k].min(urgent_each).min(rem);
                caps[k] = take;
                rem -= take;
                est[k] = est[k].saturating_sub(take);
            }
        }
    }

    for k in 0..count {
        if est[k] > 0 {
            active[k] = true;
            active_n += 1;
        }
    }
    while active_n > 0 && rem > 0 {
        let share = rem / active_n;
        let mut progressed = false;
        for k in 0..count {
            if active[k] && est[k] <= share {
                caps[k] += est[k];
                rem -= est[k];
                active[k] = false;
                active_n -= 1;
                progressed = true;
            }
        }
        if !progressed {
            let base = rem / active_n;
            let mut extra = rem % active_n;
            for step in 0..count {
                let k = (rot + step) % count;
                if active[k] {
                    caps[k] += base + usize::from(extra > 0);
                    if extra > 0 {
                        extra -= 1;
                    }
                }
            }
            break;
        }
    }
    caps
}

#[inline]
fn snapshot_shard_range(
    start_shard: usize,
    end_shard: usize,
    max_pages: usize,
    rot: usize,
    entries: &mut Vec<DirtyPage>,
    data: &mut PageAlignedVec,
    scratch: &mut Vec<(usize, usize, u64)>,
) -> bool {
    let caps = compute_fair_caps(start_shard, end_shard, max_pages, rot);
    let mut more_dirty = false;
    let mut unused_slack = 0usize;
    for (k, i) in (start_shard..end_shard).enumerate() {
        let avail = max_pages.saturating_sub(entries.len());
        if avail == 0 {
            let guard = SHARDS[i].lock();
            if let Some(db) = guard.as_ref() {
                if db.bpm.dirty_count() > 0 {
                    more_dirty = true;
                }
            }
            continue;
        }
        let shard_budget = caps[k].saturating_add(unused_slack).min(avail);
        let mut guard = SHARDS[i].lock();
        if let Some(db) = guard.as_mut() {
            if db.bpm.dirty_count() == 0 {
                unused_slack = shard_budget;
                continue;
            }
            if shard_budget == 0 {
                more_dirty = true;
                continue;
            }
            if db.bpm.collect_dirty_batch(shard_budget, scratch) {
                more_dirty = true;
            }
            unused_slack = shard_budget.saturating_sub(scratch.len());
            if scratch.is_empty() {
                continue;
            }
            // Sort only the selected `<= shard_budget` entries by `page_id` so `entries` and `data`
            // are emitted in strictly ascending `home` LBA order across the entire shard range.
            scratch.sort_unstable_by_key(|&(pid, _, _)| pid);
            let base_page = db.bpm.base_page();
            for &(pid, fid, gen) in scratch.iter() {
                entries.push(DirtyPage {
                    shard: i as u8,
                    page_id: pid,
                    gen,
                    home: (pid + base_page) as u64,
                });
                data.push(db.bpm.frame_data(fid));
            }
        }
    }
    more_dirty
}

#[inline]
fn clean_shard_slice(entries: &[DirtyPage], start_shard: usize, end_shard: usize) {
    if entries.is_empty() {
        return;
    }
    let mut pos = 0;
    let len = entries.len();
    for i in start_shard..end_shard {
        while pos < len && (entries[pos].shard as usize) < i {
            pos += 1;
        }
        let shard_start = pos;
        while pos < len && (entries[pos].shard as usize) == i {
            pos += 1;
        }
        if shard_start == pos {
            continue;
        }
        let mut guard = SHARDS[i].lock();
        if let Some(db) = guard.as_mut() {
            let _ = db.bpm.mark_clean_batch(&entries[shard_start..pos]);
        }
    }
}

/// Lock-free refresh of `NEED_CHECKPOINT` and `NEED_URGENT_CHECKPOINT` from `SHARD_WATERMARK` and
/// `SHARD_URGENT` (updated inside `mark_clean_batch` / `publish_dirty_est`), avoiding a second
/// 64-shard spinlock sweep on `Hart 14`.
fn refresh_checkpoint_flags() {
    let mut any_watermark = false;
    let mut any_urgent = false;
    for i in 0..SHARD_COUNT {
        if super::bpm::SHARD_WATERMARK[i].load(Ordering::Relaxed) {
            any_watermark = true;
        }
        if super::bpm::SHARD_URGENT[i].load(Ordering::Relaxed) {
            any_urgent = true;
        }
    }
    if any_watermark {
        super::bpm::NEED_CHECKPOINT.store(true, Ordering::Relaxed);
    }
    super::bpm::NEED_URGENT_CHECKPOINT.store(any_urgent, Ordering::Release);
}

/// Polled by Hart 5 (`Ledger-B`) to snapshot or mark clean/trim WAL segments 32..64 (`SHARDS[32..64]`)
/// in parallel with Hart 6 / Hart 7 on WAL segments 0..32 (`SHARDS[0..32]`).
#[inline]
pub fn try_run_wal_b_job() -> bool {
    let job_addr = WAL_B_JOB_PTR.swap(0, Ordering::AcqRel);
    if job_addr == 0 {
        return false;
    }
    // SAFETY: `job_addr` was published on the caller's stack while holding `WAL.lock()` and the
    // publisher spins on `WAL_B_JOB_DONE` with `Acquire` ordering before returning from the scope.
    unsafe {
        match &*(job_addr as *const WalBJob) {
            WalBJob::Snapshot {
                max_pages_b,
                rot_b,
                entries_b,
                data_b,
                scratch_b,
                more_dirty_b,
            } => {
                let more = snapshot_shard_range(
                    SHARD_COUNT / 2,
                    SHARD_COUNT,
                    *max_pages_b,
                    *rot_b,
                    &mut **entries_b,
                    &mut **data_b,
                    &mut **scratch_b,
                );
                **more_dirty_b = more;
            }
            WalBJob::Clean { entries_b } => {
                clean_shard_slice(&**entries_b, SHARD_COUNT / 2, SHARD_COUNT);
            }
        }
    }
    WAL_B_JOB_DONE.store(true, Ordering::Release);
    true
}

/// Registers a callback invoked inside `checkpoint()` before snapshotting dirty shard pages.
pub fn set_pre_snapshot_hook(hook: fn()) {
    PRE_SNAPSHOT_HOOK.store(hook as usize, Ordering::Release);
}

/// Registers a callback invoked inside `checkpoint()` before writing the WAL commit block.
pub fn set_pre_commit_hook(hook: fn(&Mutex<StorageContext>) -> Result<(), StorageError>) {
    PRE_COMMIT_HOOK.store(hook as usize, Ordering::Release);
}

/// Legacy `SHARDSH4` WAL pages (two areas of 32,768 pages = 128 MB each).
pub const WAL_PAGES: usize = 65536;
/// `SHARDSH5` WAL pages on >=16 GB drives (two areas of 131,072 pages = 512 MB each = 1.00 GiB total).
pub const WAL_PAGES_V5: usize = 262_144;

/// Maximum dirty pages snapshotted in one WAL pass (`65,536` pages = `256 MB` inside each `512 MB`
/// `SHARDSH5` WAL area, halving `NVME_CMD_FLUSH` barrier frequency and doubling leaf coalescing).
pub const MAX_CHECKPOINT_PAGES: usize = 65_536;
const HALF_CHECKPOINT_PAGES: usize = MAX_CHECKPOINT_PAGES / 2;

const DESC_MAGIC: u64 = 0x5741_4C5F_4445_5343; // "WAL_DESC"
const COMMIT_MAGIC: u64 = 0x5741_4C5F_434D_4954; // "WAL_CMIT" (legacy scalar checksum)
const COMMIT_MAGIC_V2: u64 = 0x5741_4C5F_434D_5432; // "WAL_CMT2" (16-lane RVV parallel checksum)
const DESC_HDR: usize = 32;
const ENTRIES_PER_DESC: usize = (4096 - DESC_HDR) / 8;

/// Statistics: [0]=checkpoints, [1]=pages written to WAL, [2]=pages applied home, [3]=ticks spent.
pub static WAL_STATS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

struct WalState {
    ready: bool,
    base: usize,
    area_pages: usize,
    epoch: u64,
    area: usize,
    pos: usize,
    seq: u64,
    pending_vlog_pos: [u64; super::vlog::VLOG_STRIPES],
    entries_a: Vec<DirtyPage>,
    data_a: PageAlignedVec,
    scratch_a: Vec<(usize, usize, u64)>,
    entries_b: Vec<DirtyPage>,
    data_b: PageAlignedVec,
    scratch_b: Vec<(usize, usize, u64)>,
}

static WAL: Mutex<WalState> = Mutex::new(WalState {
    ready: false,
    base: 0,
    area_pages: 0,
    epoch: 0,
    area: 0,
    pos: 0,
    seq: 1,
    pending_vlog_pos: [0; super::vlog::VLOG_STRIPES],
    entries_a: Vec::new(),
    data_a: PageAlignedVec::new(),
    scratch_a: Vec::new(),
    entries_b: Vec::new(),
    data_b: PageAlignedVec::new(),
    scratch_b: Vec::new(),
});

fn checksum(pages: &[AlignedBlock], mut h: u64) -> u64 {
    for p in pages {
        for w in p.bytes.chunks_exact(8) {
            let v = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
            h = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= h >> 32;
        }
    }
    h
}

/// 16-lane (`1024`-bit RVV 1.0 `VLEN=1024` on A100 / 4x `VLEN=256` on X100) parallel checksum
/// state with zero loop-carried serial dependency across `128`-byte chunks.
#[inline]
fn checksum_v2_init(seed: u64) -> [u64; 16] {
    let mut lanes = [0u64; 16];
    for i in 0..16 {
        lanes[i] = seed
            .wrapping_add((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
            ^ 0xBF58_476D_1CE4_E5B9;
    }
    lanes
}

fn checksum_v2_update(lanes: &mut [u64; 16], pages: &[AlignedBlock]) {
    if pages.is_empty() {
        return;
    }
    const MUL: u64 = 0x9E37_79B9_7F4A_7C15;
    #[cfg(target_arch = "riscv64")]
    {
        let ptr = pages.as_ptr() as usize;
        let end = ptr + pages.len() * 4096;
        let sh32: usize = 32;
        // SAFETY: `lanes` is an 8-byte-aligned `[u64; 16]` (`128` bytes), and `pages` is a
        // non-empty slice of 64-byte-aligned `4096`-byte `AlignedBlock`s (`end - ptr` is a
        // positive multiple of `256`). With `e64, m4`, `VLMAX` is `16` on `VLEN=256` (X100) and
        // `64` on `VLEN=1024` (A100), so `vsetivli zero, 16, e64, m4` sets `vl = 16` (`128` bytes)
        // identically on every hart, using unit-stride `vle64.v` instead of microcoded `vlseg8e8.v`.
        unsafe {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m4, ta, ma",
                "vle64.v v8, ({lanes})",
                "2:",
                "vle64.v v12, ({ptr})",
                "addi {p2}, {ptr}, 128",
                "vle64.v v16, ({p2})",
                "addi {ptr}, {ptr}, 256",
                "vxor.vv v8, v8, v12",
                "vmul.vx v8, v8, {mul}",
                "vsrl.vx v12, v8, {sh32}",
                "vxor.vv v8, v8, v12",
                "vxor.vv v8, v8, v16",
                "vmul.vx v8, v8, {mul}",
                "vsrl.vx v16, v8, {sh32}",
                "vxor.vv v8, v8, v16",
                "bne {ptr}, {end}, 2b",
                "vse64.v v8, ({lanes})",
                lanes = in(reg) lanes.as_mut_ptr(),
                ptr = inout(reg) ptr => _,
                p2 = out(reg) _,
                end = in(reg) end,
                mul = in(reg) MUL as usize,
                sh32 = in(reg) sh32,
                out("v8") _,
                out("v9") _,
                out("v10") _,
                out("v11") _,
                out("v12") _,
                out("v13") _,
                out("v14") _,
                out("v15") _,
                out("v16") _,
                out("v17") _,
                out("v18") _,
                out("v19") _,
                options(nostack),
            );
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        for p in pages {
            for chunk in p.bytes.chunks_exact(128) {
                for i in 0..16 {
                    let off = i * 8;
                    let v = u64::from_le_bytes([
                        chunk[off],
                        chunk[off + 1],
                        chunk[off + 2],
                        chunk[off + 3],
                        chunk[off + 4],
                        chunk[off + 5],
                        chunk[off + 6],
                        chunk[off + 7],
                    ]);
                    let x = (lanes[i] ^ v).wrapping_mul(MUL);
                    lanes[i] = x ^ (x >> 32);
                }
            }
        }
    }
}

#[inline]
fn checksum_v2_finalize(lanes: &[u64; 16]) -> u64 {
    let mut h = CHECKSUM_SEED;
    for &l in lanes {
        h = (h ^ l).wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^= h >> 31;
    }
    h
}

fn checksum_v2_slices(slices: &[&[AlignedBlock]], seed: u64) -> u64 {
    let mut lanes = checksum_v2_init(seed);
    for s in slices {
        checksum_v2_update(&mut lanes, s);
    }
    checksum_v2_finalize(&lanes)
}

const CHECKSUM_SEED: u64 = 0x243F_6A88_85A3_08D3;

fn bytes_of(pages: &[AlignedBlock]) -> &[u8] {
    // SAFETY: `AlignedBlock` is `repr(align(64))` holding exactly `[u8; 4096]`, so a slice of N
    // blocks is N*4096 contiguous, initialised bytes with 64-byte alignment; the returned slice
    // borrows `pages`, so it cannot outlive the data.
    unsafe { core::slice::from_raw_parts(pages.as_ptr() as *const u8, pages.len() * 4096) }
}

fn bytes_of_mut(pages: &mut [AlignedBlock]) -> &mut [u8] {
    // SAFETY: same layout argument as `bytes_of`; the exclusive borrow of `pages` is transferred.
    unsafe { core::slice::from_raw_parts_mut(pages.as_mut_ptr() as *mut u8, pages.len() * 4096) }
}

fn desc_pages_for(n: usize) -> usize {
    (n + ENTRIES_PER_DESC - 1) / ENTRIES_PER_DESC
}

fn make_desc_pages(
    entries_a: &[DirtyPage],
    entries_b: &[DirtyPage],
    epoch: u64,
    seq: u64,
) -> PageAlignedVec {
    let na = entries_a.len();
    let n = na + entries_b.len();
    let dp = desc_pages_for(n);
    let mut pages = PageAlignedVec::with_zeroed(dp);
    for (pi, page) in pages.iter_mut().enumerate() {
        page.bytes[0..8].copy_from_slice(&DESC_MAGIC.to_le_bytes());
        page.bytes[8..16].copy_from_slice(&epoch.to_le_bytes());
        page.bytes[16..24].copy_from_slice(&seq.to_le_bytes());
        page.bytes[24..28].copy_from_slice(&(n as u32).to_le_bytes());
        page.bytes[28..32].copy_from_slice(&(pi as u32).to_le_bytes());
        let first = pi * ENTRIES_PER_DESC;
        let last = core::cmp::min(first + ENTRIES_PER_DESC, n);
        for (k, idx) in (first..last).enumerate() {
            let e = if idx < na {
                &entries_a[idx]
            } else {
                &entries_b[idx - na]
            };
            let off = DESC_HDR + k * 8;
            page.bytes[off..off + 8].copy_from_slice(&e.home.to_le_bytes());
        }
    }
    pages
}

fn make_commit_page(
    epoch: u64,
    seq: u64,
    n: usize,
    sum: u64,
    vlog_pos: [u64; super::vlog::VLOG_STRIPES],
) -> PageAlignedVec {
    let mut page = PageAlignedVec::with_zeroed(1);
    let c = &mut page[0];
    c.bytes[0..8].copy_from_slice(&COMMIT_MAGIC_V2.to_le_bytes());
    c.bytes[8..16].copy_from_slice(&epoch.to_le_bytes());
    c.bytes[16..24].copy_from_slice(&seq.to_le_bytes());
    c.bytes[24..28].copy_from_slice(&(n as u32).to_le_bytes());
    c.bytes[32..40].copy_from_slice(&sum.to_le_bytes());
    c.bytes[40..48].copy_from_slice(&vlog_pos[0].to_le_bytes());
    c.bytes[48..56].copy_from_slice(&vlog_pos[1].to_le_bytes());
    c.bytes[56..64].copy_from_slice(&vlog_pos[2].to_le_bytes());
    page
}

fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

/// Publishes the WAL location; called once after recovery, before any shard is used.
pub fn init(base: usize, area_pages: usize, epoch: u64) {
    let mut st = WAL.lock();
    st.ready = true;
    st.base = base;
    st.area_pages = area_pages;
    st.epoch = epoch;
    st.area = 0;
    st.pos = 0;
    st.seq = 1;
    st.pending_vlog_pos = [0; super::vlog::VLOG_STRIPES];
    let half_cap = half_batch_limit(area_pages).min(HALF_CHECKPOINT_PAGES);
    let entries_a_cap = st.entries_a.capacity();
    if entries_a_cap < half_cap {
        st.entries_a.reserve_exact(half_cap - entries_a_cap);
    }
    let data_a_cap = st.data_a.capacity();
    if data_a_cap < half_cap {
        st.data_a.reserve_exact(half_cap - data_a_cap);
    }
    let scratch_a_cap = st.scratch_a.capacity();
    if scratch_a_cap < half_cap {
        st.scratch_a.reserve_exact(half_cap - scratch_a_cap);
    }
    let entries_b_cap = st.entries_b.capacity();
    if entries_b_cap < half_cap {
        st.entries_b.reserve_exact(half_cap - entries_b_cap);
    }
    let data_b_cap = st.data_b.capacity();
    if data_b_cap < half_cap {
        st.data_b.reserve_exact(half_cap - data_b_cap);
    }
    let scratch_b_cap = st.scratch_b.capacity();
    if scratch_b_cap < half_cap {
        st.scratch_b.reserve_exact(half_cap - scratch_b_cap);
    }
}

#[derive(Clone, Copy)]
struct FoundBatch {
    seq: u64,
    start: usize, // absolute block id of the first descriptor page
    n: usize,
}

/// Walks one area and returns `(second_last, last)` structurally valid batches (descriptor + commit headers).
fn scan_area(
    storage: &mut StorageContext,
    area_base: usize,
    area_pages: usize,
    epoch: u64,
) -> (Option<FoundBatch>, Option<FoundBatch>) {
    let mut page = AlignedBlock::new();
    let mut pos = 0usize;
    let mut prev_seq: Option<u64> = None;
    let mut second_last = None;
    let mut last = None;
    while pos + 2 <= area_pages {
        if storage.read_block(area_base + pos, &mut page.bytes).is_err() {
            break;
        }
        if rd_u64(&page.bytes, 0) != DESC_MAGIC || rd_u64(&page.bytes, 8) != epoch || rd_u32(&page.bytes, 28) != 0 {
            break;
        }
        let seq = rd_u64(&page.bytes, 16);
        let n = rd_u32(&page.bytes, 24) as usize;
        if let Some(p) = prev_seq {
            if seq != p + 1 {
                break;
            }
        }
        if n == 0 {
            break;
        }
        let total = desc_pages_for(n) + n + 1;
        if pos + total > area_pages {
            break;
        }
        let commit_at = area_base + pos + desc_pages_for(n) + n;
        if storage.read_block(commit_at, &mut page.bytes).is_err() {
            break;
        }
        let commit_magic = rd_u64(&page.bytes, 0);
        if (commit_magic != COMMIT_MAGIC && commit_magic != COMMIT_MAGIC_V2)
            || rd_u64(&page.bytes, 8) != epoch
            || rd_u64(&page.bytes, 16) != seq
            || rd_u32(&page.bytes, 24) as usize != n
        {
            break;
        }
        second_last = last;
        last = Some(FoundBatch { seq, start: area_base + pos, n });
        prev_seq = Some(seq);
        pos += total;
    }
    (second_last, last)
}

fn verify_batch_checksum(pages: &[AlignedBlock], dp_plus_n: usize, commit: &AlignedBlock) -> bool {
    let stored_sum = rd_u64(&commit.bytes, 32);
    let magic = rd_u64(&commit.bytes, 0);
    let actual = if magic == COMMIT_MAGIC_V2 {
        checksum_v2_slices(&[&pages[..dp_plus_n]], CHECKSUM_SEED)
    } else {
        checksum(&pages[..dp_plus_n], CHECKSUM_SEED)
    };
    actual == stored_sum
}

fn read_verified_batch_vlog_pos(
    storage: &mut StorageContext,
    batch: FoundBatch,
) -> Option<[u64; super::vlog::VLOG_STRIPES]> {
    let dp = desc_pages_for(batch.n);
    let mut pages = alloc::vec![AlignedBlock::new(); dp + batch.n + 1];
    if storage.read_blocks(batch.start, bytes_of_mut(&mut pages)).is_err() {
        return None;
    }
    let commit = &pages[dp + batch.n];
    if !verify_batch_checksum(&pages, dp + batch.n, commit) {
        return None;
    }
    Some([
        rd_u64(&commit.bytes, 40),
        rd_u64(&commit.bytes, 48),
        rd_u64(&commit.bytes, 56),
    ])
}

/// Re-applies the newest committed batch of the current epoch and returns
/// `(applied_pages, committed_vlog_positions)`.
pub fn recover_with_vlog(
    storage: &mut StorageContext,
    base: usize,
    area_pages: usize,
    epoch: u64,
) -> (usize, Option<[u64; super::vlog::VLOG_STRIPES]>) {
    let (a_prev, a_last) = scan_area(storage, base, area_pages, epoch);
    let (b_prev, b_last) = scan_area(storage, base + area_pages, area_pages, epoch);
    let cands = [a_prev, a_last, b_prev, b_last];
    let mut newest: Option<FoundBatch> = None;
    let mut runner_up: Option<FoundBatch> = None;
    for c in cands.into_iter().flatten() {
        match newest {
            None => newest = Some(c),
            Some(cur) if c.seq > cur.seq => {
                runner_up = Some(cur);
                newest = Some(c);
            }
            Some(cur) if c.seq < cur.seq => {
                if runner_up.map_or(true, |r| c.seq > r.seq) {
                    runner_up = Some(c);
                }
            }
            _ => {}
        }
    }
    let Some(batch) = newest else {
        return (0, None);
    };

    let dp = desc_pages_for(batch.n);
    let mut pages = alloc::vec![AlignedBlock::new(); dp + batch.n + 1];
    if storage.read_blocks(batch.start, bytes_of_mut(&mut pages)).is_err() {
        return (0, runner_up.and_then(|r| read_verified_batch_vlog_pos(storage, r)));
    }
    let commit = &pages[dp + batch.n];
    if !verify_batch_checksum(&pages, dp + batch.n, commit) {
        // Torn batch: it was never committed, so nothing of it may be applied. The previous
        // batch (`runner_up`) was fully applied before this one was started; preserve its `vlog_pos`.
        tracing::warn!("[wal] newest batch failed checksum, ignored");
        let prev_vlog = runner_up.and_then(|r| read_verified_batch_vlog_pos(storage, r));
        return (0, prev_vlog);
    }

    let vlog_pos = [
        rd_u64(&commit.bytes, 40),
        rd_u64(&commit.bytes, 48),
        rd_u64(&commit.bytes, 56),
    ];

    let mut applied = 0;
    for i in 0..batch.n {
        let home = rd_u64(
            &pages[i / ENTRIES_PER_DESC].bytes,
            DESC_HDR + (i % ENTRIES_PER_DESC) * 8,
        ) as usize;
        let data = &pages[dp + i];
        if storage.write_block(home, &data.bytes).is_ok() {
            applied += 1;
        }
    }
    (applied, Some(vlog_pos))
}

/// Re-applies the newest committed batch of the current epoch. Returns the number of pages applied.
pub fn recover(storage: &mut StorageContext, base: usize, area_pages: usize, epoch: u64) -> usize {
    recover_with_vlog(storage, base, area_pages, epoch).0
}

#[inline]
fn half_batch_limit(area_pages: usize) -> usize {
    // Ensure `dp + 2 * half_max + 1 <= area_pages` (`dp <= 130` for `65,536` pages) even on small test areas.
    let safe_total = area_pages.saturating_sub(256);
    HALF_CHECKPOINT_PAGES.min((safe_total / 2).max(1))
}

fn snapshot_dirty_shards(
    half_max: usize,
    entries_a: &mut Vec<DirtyPage>,
    data_a: &mut PageAlignedVec,
    scratch_a: &mut Vec<(usize, usize, u64)>,
    entries_b: &mut Vec<DirtyPage>,
    data_b: &mut PageAlignedVec,
    scratch_b: &mut Vec<(usize, usize, u64)>,
) -> bool {
    entries_a.clear();
    data_a.clear();
    entries_b.clear();
    data_b.clear();

    let rot = WAL_FAIR_ROT.fetch_add(1, Ordering::Relaxed);
    let mid_shard = SHARD_COUNT / 2;
    if WAL_B_ONLINE.load(Ordering::Relaxed) {
        let mut more_b = false;
        let job = WalBJob::Snapshot {
            max_pages_b: half_max,
            rot_b: rot,
            entries_b: entries_b as *mut Vec<DirtyPage>,
            data_b: data_b as *mut PageAlignedVec,
            scratch_b: scratch_b as *mut Vec<(usize, usize, u64)>,
            more_dirty_b: &mut more_b as *mut bool,
        };
        let job_addr = &job as *const WalBJob as usize;
        WAL_B_JOB_DONE.store(false, Ordering::Release);
        WAL_B_JOB_PTR.store(job_addr, Ordering::Release);

        let more_a = snapshot_shard_range(
            0,
            mid_shard,
            half_max,
            rot,
            entries_a,
            data_a,
            scratch_a,
        );

        if WAL_B_JOB_PTR
            .compare_exchange(job_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            more_b = snapshot_shard_range(
                mid_shard,
                SHARD_COUNT,
                half_max,
                rot,
                entries_b,
                data_b,
                scratch_b,
            );
        } else {
            while !WAL_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        more_a || more_b
    } else {
        let more_a = snapshot_shard_range(
            0,
            mid_shard,
            half_max,
            rot,
            entries_a,
            data_a,
            scratch_a,
        );
        let more_b = snapshot_shard_range(
            mid_shard,
            SHARD_COUNT,
            half_max,
            rot,
            entries_b,
            data_b,
            scratch_b,
        );
        more_a || more_b
    }
}

fn clean_shards_parallel(entries_a: &[DirtyPage], entries_b: &[DirtyPage]) {
    let mid_shard = SHARD_COUNT / 2;
    // Only dispatch `WalBJob::Clean` to `Hart 5` when invoked synchronously by `Hart 6` at a
    // transaction boundary (where `Hart 5` is waiting in `poll_wal_b_assist`). When `Hart 14`
    // flushes in the background, `Hart 14` cleans all 64 shards directly without stalling `Hart 5`.
    if super::current_hart() == 6 && WAL_B_ONLINE.load(Ordering::Relaxed) && !entries_b.is_empty() {
        let job = WalBJob::Clean {
            entries_b: entries_b as *const [DirtyPage],
        };
        let job_addr = &job as *const WalBJob as usize;
        WAL_B_JOB_DONE.store(false, Ordering::Release);
        WAL_B_JOB_PTR.store(job_addr, Ordering::Release);

        clean_shard_slice(entries_a, 0, mid_shard);

        if WAL_B_JOB_PTR
            .compare_exchange(job_addr, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            clean_shard_slice(entries_b, mid_shard, SHARD_COUNT);
        } else {
            while !WAL_B_JOB_DONE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    } else {
        clean_shard_slice(entries_a, 0, mid_shard);
        clean_shard_slice(entries_b, mid_shard, SHARD_COUNT);
    }
    refresh_checkpoint_flags();
}

/// Non-blocking transaction-boundary WAL snapshot invoked by Hart 6 (`Ledger-A`).
///
/// Captures a transaction-consistent RAM snapshot of dirty pages across Shards `0..32` (Hart 6)
/// and Shards `32..64` (Hart 5) in parallel, then hands the snapshot to `Hart 14` (`WAL-Flush`)
/// so NVMe DMA writes execute on dedicated `Queue 3` in the background while `Harts 5, 6, 7`
/// continue 3-stripe execution uninterrupted.
pub fn checkpoint_nonblocking() -> bool {
    if !WAL_BG_ONLINE.load(Ordering::Relaxed) {
        let _ = checkpoint();
        return true;
    }
    if WAL_BG_PENDING.load(Ordering::Acquire) {
        return false;
    }
    let Some(mut st) = WAL.try_lock() else {
        return false;
    };
    if !st.ready {
        return true;
    }
    if WAL_BG_PENDING.load(Ordering::Acquire) {
        return false;
    }

    let t0 = crate::clint::mtime();
    let pre_snap_addr = PRE_SNAPSHOT_HOOK.load(Ordering::Acquire);
    if pre_snap_addr != 0 {
        // SAFETY: `pre_snap_addr` was stored from a valid `fn()` in `set_pre_snapshot_hook`.
        let hook: fn() = unsafe { core::mem::transmute(pre_snap_addr) };
        hook();
    }
    super::bpm::NEED_CHECKPOINT.store(false, Ordering::Relaxed);
    WAL_MORE_DIRTY.store(false, Ordering::Relaxed);

    let half_max = half_batch_limit(st.area_pages);
    let mut entries_a = core::mem::take(&mut st.entries_a);
    let mut data_a = core::mem::take(&mut st.data_a);
    let mut scratch_a = core::mem::take(&mut st.scratch_a);
    let mut entries_b = core::mem::take(&mut st.entries_b);
    let mut data_b = core::mem::take(&mut st.data_b);
    let mut scratch_b = core::mem::take(&mut st.scratch_b);

    let more_dirty = snapshot_dirty_shards(
        half_max,
        &mut entries_a,
        &mut data_a,
        &mut scratch_a,
        &mut entries_b,
        &mut data_b,
        &mut scratch_b,
    );
    let vlog_pos = super::vlog::current_positions();
    WAL_MORE_DIRTY.store(more_dirty, Ordering::Relaxed);

    let has_dirty = !entries_a.is_empty() || !entries_b.is_empty();
    st.pending_vlog_pos = vlog_pos;
    st.entries_a = entries_a;
    st.data_a = data_a;
    st.scratch_a = scratch_a;
    st.entries_b = entries_b;
    st.data_b = data_b;
    st.scratch_b = scratch_b;

    WAL_STATS[3].fetch_add(crate::clint::mtime() - t0, Ordering::Relaxed);
    if has_dirty {
        WAL_BG_PENDING.store(true, Ordering::Release);
    }
    true
}

/// Polled by `Hart 14` (`WAL-Flush`) to persist a snapshotted WAL batch + `VLOG` tail to NVMe SSD
/// in the background while Harts 5, 6, 7 continue 3-stripe block processing in DRAM.
pub fn try_run_wal_bg_flush() -> bool {
    if !WAL_BG_PENDING.load(Ordering::Acquire) {
        return false;
    }
    let mut st = WAL.lock();
    if !WAL_BG_PENDING.load(Ordering::Acquire) {
        return false;
    }
    let Some(storage) = GLOBAL_STORAGE.lock().clone() else {
        WAL_BG_PENDING.store(false, Ordering::Release);
        return false;
    };
    let t0 = crate::clint::mtime();

    let vlog_pos = st.pending_vlog_pos;
    let entries_a = core::mem::take(&mut st.entries_a);
    let data_a = core::mem::take(&mut st.data_a);
    let entries_b = core::mem::take(&mut st.entries_b);
    let data_b = core::mem::take(&mut st.data_b);

    if !entries_a.is_empty() || !entries_b.is_empty() {
        if write_batch_split(
            &mut st, &storage, &entries_a, &data_a, &entries_b, &data_b, vlog_pos,
        )
        .is_ok()
        {
            clean_shards_parallel(&entries_a, &entries_b);
            WAL_STATS[0].fetch_add(1, Ordering::Relaxed);
        }
    }

    WAL_STATS[3].fetch_add(crate::clint::mtime() - t0, Ordering::Relaxed);
    st.entries_a = entries_a;
    st.data_a = data_a;
    st.entries_b = entries_b;
    st.data_b = data_b;
    WAL_BG_PENDING.store(false, Ordering::Release);
    true
}

/// Synchronous backpressure WAL relief invoked by Hart 6 only when `NEED_URGENT_CHECKPOINT` is set
/// (meaning at least one shard grew near `max_frames` while `Hart 14`'s background NVMe flush was
/// still in flight). Flushes any pending snapshot and persists bounded fair WAL batches just until
/// every shard regains clean frame headroom (`!NEED_URGENT_CHECKPOINT`), preventing `IoError`
/// panics without pausing for a full multi-gigabyte drain.
pub fn checkpoint_urgent() -> Result<usize, StorageError> {
    let mut st = WAL.lock();
    if !st.ready {
        super::bpm::NEED_URGENT_CHECKPOINT.store(false, Ordering::Release);
        return Ok(0);
    }
    let storage = match GLOBAL_STORAGE.lock().clone() {
        Some(s) => s,
        None => {
            super::bpm::NEED_URGENT_CHECKPOINT.store(false, Ordering::Release);
            return Ok(0);
        }
    };
    let t0 = crate::clint::mtime();
    let is_h6 = super::current_hart() == 6;

    let mut entries_a = core::mem::take(&mut st.entries_a);
    let mut data_a = core::mem::take(&mut st.data_a);
    let mut scratch_a = core::mem::take(&mut st.scratch_a);
    let mut entries_b = core::mem::take(&mut st.entries_b);
    let mut data_b = core::mem::take(&mut st.data_b);
    let mut scratch_b = core::mem::take(&mut st.scratch_b);

    let mut total_persisted = 0usize;
    if WAL_BG_PENDING.load(Ordering::Acquire) {
        let pending_pages = entries_a.len() + entries_b.len();
        let pending_vlog = st.pending_vlog_pos;
        if pending_pages > 0 {
            if is_h6 {
                crate::watchdog::heartbeat_hart6(crate::clint::mtime());
            }
            if let Err(e) = write_batch_split(
                &mut st,
                &storage,
                &entries_a,
                &data_a,
                &entries_b,
                &data_b,
                pending_vlog,
            ) {
                st.entries_a = entries_a;
                st.data_a = data_a;
                st.scratch_a = scratch_a;
                st.entries_b = entries_b;
                st.data_b = data_b;
                st.scratch_b = scratch_b;
                WAL_BG_PENDING.store(false, Ordering::Release);
                return Err(e);
            }
            clean_shards_parallel(&entries_a, &entries_b);
            WAL_STATS[0].fetch_add(1, Ordering::Relaxed);
            total_persisted += pending_pages;
        }
        WAL_BG_PENDING.store(false, Ordering::Release);
    }

    if !super::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire) {
        WAL_STATS[3].fetch_add(crate::clint::mtime() - t0, Ordering::Relaxed);
        st.entries_a = entries_a;
        st.data_a = data_a;
        st.scratch_a = scratch_a;
        st.entries_b = entries_b;
        st.data_b = data_b;
        st.scratch_b = scratch_b;
        return Ok(total_persisted);
    }

    let pre_snap_addr = PRE_SNAPSHOT_HOOK.load(Ordering::Acquire);
    if pre_snap_addr != 0 {
        // SAFETY: `pre_snap_addr` was stored from a valid `fn()` in `set_pre_snapshot_hook`.
        let hook: fn() = unsafe { core::mem::transmute(pre_snap_addr) };
        hook();
    }

    let half_max = half_batch_limit(st.area_pages);
    let mut result = Ok(total_persisted);
    loop {
        if is_h6 {
            crate::watchdog::heartbeat_hart6(crate::clint::mtime());
        }
        super::bpm::NEED_CHECKPOINT.store(false, Ordering::Relaxed);
        let more_dirty = snapshot_dirty_shards(
            half_max,
            &mut entries_a,
            &mut data_a,
            &mut scratch_a,
            &mut entries_b,
            &mut data_b,
            &mut scratch_b,
        );
        let vlog_pos = super::vlog::current_positions();
        WAL_MORE_DIRTY.store(more_dirty, Ordering::Relaxed);

        let batch_pages = entries_a.len() + entries_b.len();
        if batch_pages == 0 {
            super::bpm::NEED_URGENT_CHECKPOINT.store(false, Ordering::Release);
            break;
        }

        if let Err(e) = write_batch_split(
            &mut st, &storage, &entries_a, &data_a, &entries_b, &data_b, vlog_pos,
        ) {
            result = Err(e);
            break;
        }

        clean_shards_parallel(&entries_a, &entries_b);
        WAL_STATS[0].fetch_add(1, Ordering::Relaxed);
        total_persisted += batch_pages;
        result = Ok(total_persisted);

        if !super::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire) || !more_dirty {
            break;
        }
    }

    WAL_STATS[3].fetch_add(crate::clint::mtime() - t0, Ordering::Relaxed);
    st.entries_a = entries_a;
    st.data_a = data_a;
    st.scratch_a = scratch_a;
    st.entries_b = entries_b;
    st.data_b = data_b;
    st.scratch_b = scratch_b;
    result
}

/// Writes all dirty pages of all shards atomically (WAL commit, then in-place apply).
/// Must be called by the ledger writer between transactions so the cut is consistent.
/// Returns the number of pages persisted.
pub fn checkpoint() -> Result<usize, StorageError> {
    let mut st = WAL.lock();
    if !st.ready {
        return Ok(0);
    }
    let storage = match GLOBAL_STORAGE.lock().clone() {
        Some(s) => s,
        None => return Ok(0),
    };
    let t0 = crate::clint::mtime();

    let mut entries_a = core::mem::take(&mut st.entries_a);
    let mut data_a = core::mem::take(&mut st.data_a);
    let mut scratch_a = core::mem::take(&mut st.scratch_a);
    let mut entries_b = core::mem::take(&mut st.entries_b);
    let mut data_b = core::mem::take(&mut st.data_b);
    let mut scratch_b = core::mem::take(&mut st.scratch_b);

    let mut total_persisted = 0usize;
    let mut result = Ok(0usize);

    // If a background snapshot was queued just before `checkpoint()` acquired `WAL.lock()`,
    // flush that pending snapshot first.
    if WAL_BG_PENDING.load(Ordering::Acquire) {
        let pending_pages = entries_a.len() + entries_b.len();
        let pending_vlog = st.pending_vlog_pos;
        if pending_pages > 0 {
            if let Err(e) = write_batch_split(
                &mut st,
                &storage,
                &entries_a,
                &data_a,
                &entries_b,
                &data_b,
                pending_vlog,
            ) {
                st.entries_a = entries_a;
                st.data_a = data_a;
                st.scratch_a = scratch_a;
                st.entries_b = entries_b;
                st.data_b = data_b;
                st.scratch_b = scratch_b;
                WAL_BG_PENDING.store(false, Ordering::Release);
                return Err(e);
            }
            clean_shards_parallel(&entries_a, &entries_b);
            total_persisted += pending_pages;
            result = Ok(total_persisted);
        }
        WAL_BG_PENDING.store(false, Ordering::Release);
    }

    let pre_snap_addr = PRE_SNAPSHOT_HOOK.load(Ordering::Acquire);
    if pre_snap_addr != 0 {
        // SAFETY: `pre_snap_addr` was stored from a valid `fn()` in `set_pre_snapshot_hook`.
        let hook: fn() = unsafe { core::mem::transmute(pre_snap_addr) };
        hook();
    }
    super::bpm::NEED_CHECKPOINT.store(false, Ordering::Relaxed);
    super::bpm::NEED_URGENT_CHECKPOINT.store(false, Ordering::Release);
    WAL_MORE_DIRTY.store(false, Ordering::Relaxed);

    let half_max = half_batch_limit(st.area_pages);
    loop {
        let more_dirty = snapshot_dirty_shards(
            half_max,
            &mut entries_a,
            &mut data_a,
            &mut scratch_a,
            &mut entries_b,
            &mut data_b,
            &mut scratch_b,
        );
        let vlog_pos = super::vlog::current_positions();

        let batch_pages = entries_a.len() + entries_b.len();
        if batch_pages == 0 {
            break;
        }

        if let Err(e) = write_batch_split(
            &mut st, &storage, &entries_a, &data_a, &entries_b, &data_b, vlog_pos,
        ) {
            result = Err(e);
            break;
        }

        clean_shards_parallel(&entries_a, &entries_b);

        total_persisted += batch_pages;
        result = Ok(total_persisted);
        if !more_dirty {
            break;
        }
    }

    if total_persisted > 0 {
        WAL_STATS[0].fetch_add(1, Ordering::Relaxed);
    }
    WAL_STATS[3].fetch_add(crate::clint::mtime() - t0, Ordering::Relaxed);
    st.entries_a = entries_a;
    st.data_a = data_a;
    st.scratch_a = scratch_a;
    st.entries_b = entries_b;
    st.data_b = data_b;
    st.scratch_b = scratch_b;
    result
}

fn write_wal_slice(
    storage: &alloc::sync::Arc<Mutex<StorageContext>>,
    start_block: usize,
    data: &[AlignedBlock],
) -> Result<(), StorageError> {
    const WAL_WRITE_CHUNK: usize = 512; // 512 * 4 KB = 2 MB per pipelined (16 * 128 KB) NVMe doorbell
    let n = data.len();
    let mut written = 0;
    while written < n {
        let chunk = (n - written).min(WAL_WRITE_CHUNK);
        let slice = bytes_of(&data[written..written + chunk]);
        if let Some(res) = super::fast_write_blocks(start_block + written, slice) {
            res?;
        } else {
            storage.lock().write_blocks(start_block + written, slice)?;
        }
        written += chunk;
    }
    Ok(())
}

fn apply_sorted_home_runs(
    storage: &alloc::sync::Arc<Mutex<StorageContext>>,
    entries: &[DirtyPage],
    data: &[AlignedBlock],
) -> Result<(), StorageError> {
    const MAX_HOME_RUN: usize = 512;
    let n = entries.len();
    let nvme_scatter = crate::nvme::is_active();
    let mut scatter_buf: [(usize, *const [u8; 4096]); crate::nvme::MAX_SCATTER_BATCH] =
        [(0, core::ptr::null()); crate::nvme::MAX_SCATTER_BATCH];
    let mut scatter_len = 0usize;

    let mut k = 0;
    while k < n {
        let first_home = entries[k].home;
        let mut run_len = 1;
        while k + run_len < n
            && run_len < MAX_HOME_RUN
            && entries[k + run_len].home == first_home + run_len as u64
        {
            run_len += 1;
        }
        if nvme_scatter && run_len < 4 {
            for r in 0..run_len {
                scatter_buf[scatter_len] = (
                    (first_home as usize) + r,
                    &data[k + r].bytes as *const [u8; 4096],
                );
                scatter_len += 1;
                if scatter_len == crate::nvme::MAX_SCATTER_BATCH {
                    // SAFETY: `entries` are sorted with strictly distinct `home` block IDs, and
                    // `data` borrows valid 4 KB `AlignedBlock` slices for the duration of the call.
                    if let Some(res) = unsafe { super::fast_write_scatter_frames(&scatter_buf) } {
                        res?;
                    }
                    scatter_len = 0;
                }
            }
        } else {
            if scatter_len > 0 {
                // SAFETY: All `scatter_len` entries reference distinct `home` blocks and valid 4 KB slices.
                if let Some(res) =
                    unsafe { super::fast_write_scatter_frames(&scatter_buf[..scatter_len]) }
                {
                    res?;
                }
                scatter_len = 0;
            }
            let slice = bytes_of(&data[k..k + run_len]);
            if let Some(res) = super::fast_write_blocks(first_home as usize, slice) {
                res?;
            } else {
                storage
                    .lock()
                    .write_blocks(first_home as usize, slice)?;
            }
        }
        WAL_STATS[2].fetch_add(run_len as u64, Ordering::Relaxed);
        k += run_len;
    }
    if scatter_len > 0 {
        // SAFETY: All `scatter_len` entries reference distinct `home` blocks and valid 4 KB slices.
        if let Some(res) =
            unsafe { super::fast_write_scatter_frames(&scatter_buf[..scatter_len]) }
        {
            res?;
        }
    }
    Ok(())
}

fn write_batch_split(
    st: &mut WalState,
    storage: &alloc::sync::Arc<Mutex<StorageContext>>,
    entries_a: &[DirtyPage],
    data_a: &[AlignedBlock],
    entries_b: &[DirtyPage],
    data_b: &[AlignedBlock],
    vlog_pos: [u64; super::vlog::VLOG_STRIPES],
) -> Result<(), StorageError> {
    let na = entries_a.len();
    let nb = entries_b.len();
    let n = na + nb;
    let dp = desc_pages_for(n);
    let total = dp + n + 1;
    if st.pos + total > st.area_pages {
        st.area ^= 1;
        st.pos = 0;
    }
    let seq = st.seq;
    let desc = make_desc_pages(entries_a, entries_b, st.epoch, seq);
    let sum = checksum_v2_slices(&[&desc, data_a, data_b], CHECKSUM_SEED);
    let commit = make_commit_page(st.epoch, seq, n, sum, vlog_pos);

    // Persist all `VLOG` records referenced by this B-Tree snapshot cut before the WAL barrier & commit.
    super::vlog::flush_up_to(vlog_pos)?;

    let at = st.base + st.area * st.area_pages + st.pos;
    let hook_addr = PRE_COMMIT_HOOK.load(Ordering::Acquire);
    if hook_addr != 0 {
        // SAFETY: `hook_addr` was stored from a valid `fn(&Mutex<StorageContext>) -> Result<(), StorageError>`
        // in `set_pre_commit_hook`.
        let hook: fn(&Mutex<StorageContext>) -> Result<(), StorageError> =
            unsafe { core::mem::transmute(hook_addr) };
        hook(storage)?;
    }
    crate::watchdog::kick();
    write_wal_slice(storage, at, &desc)?;
    if na > 0 {
        write_wal_slice(storage, at + dp, data_a)?;
    }
    if nb > 0 {
        write_wal_slice(storage, at + dp + na, data_b)?;
    }
    // 1. Flush VWC so all VLOG + WAL descriptor/data blocks reach NAND before `commit`.
    // 2. Write the 4 KB `commit` block with NVMe `FUA` (`Force Unit Access`, `CDW12` bit 30) so
    //    `commit` is durable on non-volatile NAND upon completion without a second full-namespace flush.
    let _ = crate::nvme::flush_volatile_write_cache();
    if let Some(res) = super::fast_write_block_fua(at + dp + n, &commit[0].bytes) {
        res?;
    } else {
        storage.lock().write_blocks(at + dp + n, &commit[0].bytes)?;
        let _ = crate::nvme::flush_volatile_write_cache();
    }
    st.pos += total;
    st.seq += 1;
    WAL_STATS[1].fetch_add(n as u64, Ordering::Relaxed);
    crate::watchdog::kick();

    // Apply in place in ascending LBA order. Since `entries_a` (Shards 0..32) and `entries_b`
    // (Shards 32..64) are already sorted by `(shard, page_id)`, consecutive home runs are
    // already contiguous in 4KB-aligned `data_a` and `data_b` (zero-copy PRP DMA).
    if na > 0 {
        apply_sorted_home_runs(storage, entries_a, data_a)?;
    }
    if nb > 0 {
        apply_sorted_home_runs(storage, entries_b, data_b)?;
    }
    let _ = crate::nvme::flush_volatile_write_cache();
    crate::watchdog::kick();
    Ok(())
}
