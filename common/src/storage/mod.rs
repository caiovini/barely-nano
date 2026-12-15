pub mod bpm;
pub mod btree;
pub mod wal;
pub mod wallet_crypto;

#[repr(align(64))]
#[derive(Clone, Copy)]
pub struct AlignedBlock {
    pub bytes: [u8; 4096],
}

impl AlignedBlock {
    pub const fn new() -> Self {
        Self { bytes: [0; 4096] }
    }
}

impl Default for AlignedBlock {
    fn default() -> Self {
        Self::new()
    }
}

use crate::virtio::blk::VirtioBlkDevice;

use spin::Mutex;
use alloc::sync::Arc;

pub const SHARD_COUNT: usize = 16;

/// Issues a RISC-V `Zicbop` `prefetch.r 0(ptr)` cache-line read prefetch hint.
#[inline(always)]
pub fn prefetch_read(ptr: *const u8) {
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `ori zero, rs1, 1` is the architectural RISC-V Zicbop `prefetch.r 0(rs1)`
        // hint instruction; it writes to `x0`, has no architectural side effects, and never traps.
        unsafe {
            core::arch::asm!(
                "ori zero, {0}, 1",
                in(reg) ptr,
                options(nostack, preserves_flags, readonly)
            );
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = ptr;
    }
}

/// Issues a RISC-V `Zicbop` `prefetch.w 0(ptr)` cache-line write-intent prefetch hint.
#[inline(always)]
pub fn prefetch_write(ptr: *const u8) {
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `ori zero, rs1, 3` is the architectural RISC-V Zicbop `prefetch.w 0(rs1)`
        // hint instruction; it writes to `x0`, has no architectural side effects, and never traps.
        unsafe {
            core::arch::asm!(
                "ori zero, {0}, 3",
                in(reg) ptr,
                options(nostack, preserves_flags, readonly)
            );
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = ptr;
    }
}

/// Compares an 8-way hot-cache set's `gens: &[u32; 8]` and `tags: &[u32; 8]` against `(gen, tag)`
/// in a single branchless RVV 1.0 (`e32, m1, vl=8`, filling the full 256-bit X60 vector register)
/// pass and returns an 8-bit mask (`0..=0xFF`) of matching ways.
#[inline(always)]
pub fn match_8way_gen_tag(gens: &[u32; 8], tags: &[u32; 8], gen: u32, tag: u32) -> u32 {
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        let mask: usize;
        // SAFETY: `gens` and `tags` are valid references to 8 `u32` words (32 bytes each).
        // With `vsetivli zero, 8, e32, m1`, `vle32.v` reads 32 bytes (256 bits) from each pointer,
        // and `vmseq.vx` + `vmand.mm` produces the 8-bit way match mask in `v0`, copied via `vmv.x.s`.
        unsafe {
            core::arch::asm!(
                "vsetivli zero, 8, e32, m1, ta, ma",
                "vle32.v v8, ({gens})",
                "vle32.v v9, ({tags})",
                "vmseq.vx v0, v8, {gen}",
                "vmseq.vx v8, v9, {tag}",
                "vmand.mm v0, v0, v8",
                "vmv.x.s {out}, v0",
                gens = in(reg) gens.as_ptr(),
                tags = in(reg) tags.as_ptr(),
                gen = in(reg) gen,
                tag = in(reg) tag,
                out = lateout(reg) mask,
                out("v0") _,
                out("v8") _,
                out("v9") _,
                options(nostack, preserves_flags, readonly)
            );
        }
        (mask as u32) & 0xFF
    }
    #[cfg(not(all(target_arch = "riscv64", target_feature = "v")))]
    {
        let mut m = 0u32;
        for way in 0..8 {
            if gens[way] == gen && tags[way] == tag {
                m |= 1u32 << way;
            }
        }
        m
    }
}

/// Computes both `(hit_mask, free_mask)` for an 8-way hot-cache set in a single RVV 1.0
/// (`e32, m1, vl=8`) pass:
/// - `hit_mask` (`0..=0xFF`): ways where `gens[way] == gen && tags[way] == tag`
/// - `free_mask` (`0..=0xFF`): ways where `gens[way] != gen`
#[inline(always)]
pub fn match_8way_gen_tag_and_free(
    gens: &[u32; 8],
    tags: &[u32; 8],
    gen: u32,
    tag: u32,
) -> (u32, u32) {
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        let hit_mask: usize;
        let free_mask: usize;
        // SAFETY: `gens` and `tags` are valid references to 8 `u32` words (32 bytes each).
        unsafe {
            core::arch::asm!(
                "vsetivli zero, 8, e32, m1, ta, ma",
                "vle32.v v8, ({gens})",
                "vle32.v v9, ({tags})",
                "vmseq.vx v0, v8, {gen}",
                "vmsne.vx v10, v8, {gen}",
                "vmseq.vx v8, v9, {tag}",
                "vmand.mm v0, v0, v8",
                "vmv.x.s {hit_out}, v0",
                "vmv.x.s {free_out}, v10",
                gens = in(reg) gens.as_ptr(),
                tags = in(reg) tags.as_ptr(),
                gen = in(reg) gen,
                tag = in(reg) tag,
                hit_out = lateout(reg) hit_mask,
                free_out = lateout(reg) free_mask,
                out("v0") _,
                out("v8") _,
                out("v9") _,
                out("v10") _,
                options(nostack, preserves_flags, readonly)
            );
        }
        ((hit_mask as u32) & 0xFF, (free_mask as u32) & 0xFF)
    }
    #[cfg(not(all(target_arch = "riscv64", target_feature = "v")))]
    {
        let mut hit = 0u32;
        let mut free = 0u32;
        for way in 0..8 {
            if gens[way] == gen {
                if tags[way] == tag {
                    hit |= 1u32 << way;
                }
            } else {
                free |= 1u32 << way;
            }
        }
        (hit, free)
    }
}

/// Compares an 8-way hot-cache set's `tags: &[u32; 8]` against `tag` in a single RVV 1.0
/// (`e32, m1, vl=8`) pass and returns an 8-bit mask (`0..=0xFF`) of matching ways.
#[inline(always)]
pub fn match_8way_tag(tags: &[u32; 8], tag: u32) -> u32 {
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        let mask: usize;
        // SAFETY: `tags` is a valid reference to 8 `u32` words (32 bytes).
        unsafe {
            core::arch::asm!(
                "vsetivli zero, 8, e32, m1, ta, ma",
                "vle32.v v8, ({tags})",
                "vmseq.vx v0, v8, {tag}",
                "vmv.x.s {out}, v0",
                tags = in(reg) tags.as_ptr(),
                tag = in(reg) tag,
                out = lateout(reg) mask,
                out("v0") _,
                out("v8") _,
                options(nostack, preserves_flags, readonly)
            );
        }
        (mask as u32) & 0xFF
    }
    #[cfg(not(all(target_arch = "riscv64", target_feature = "v")))]
    {
        let mut m = 0u32;
        for way in 0..8 {
            if tags[way] == tag {
                m |= 1u32 << way;
            }
        }
        m
    }
}

/// Per-hart shard-lock statistics (CLINT ticks): time waiting for, and holding, shard locks.
pub static LOCK_WAIT: [core::sync::atomic::AtomicU64; 8] = [const { core::sync::atomic::AtomicU64::new(0) }; 8];
pub static LOCK_HOLD: [core::sync::atomic::AtomicU64; 8] = [const { core::sync::atomic::AtomicU64::new(0) }; 8];
pub static LOCK_ACQ: [core::sync::atomic::AtomicU64; 8] = [const { core::sync::atomic::AtomicU64::new(0) }; 8];

#[inline]
pub(crate) fn current_hart() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        let id: usize;
        // SAFETY: reads the thread-pointer register, which this kernel sets to the hart id on boot;
        // the instruction has no side effects.
        unsafe { core::arch::asm!("mv {0}, tp", out(reg) id) };
        id & 7
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

/// Spin mutex around one shard that records per-hart wait and hold times.
pub struct ShardMutex {
    inner: Mutex<Option<btree::BTree>>,
}

pub struct ShardGuard<'a> {
    guard: spin::MutexGuard<'a, Option<btree::BTree>>,
    acquired: u64,
    hart: usize,
    site: &'static core::panic::Location<'static>,
}

/// Long lock holds (> 2 ms) aggregated per (hart, call site): (hart, location, total ticks, count).
pub static LONG_HOLDS: Mutex<[Option<(usize, &'static core::panic::Location<'static>, u64, u32)>; 24]> =
    Mutex::new([None; 24]);

impl ShardMutex {
    pub const fn new() -> Self {
        Self { inner: Mutex::new(None) }
    }

    #[track_caller]
    pub fn lock(&self) -> ShardGuard<'_> {
        let site = core::panic::Location::caller();
        let t0 = crate::clint::mtime();
        let guard = self.inner.lock();
        let t1 = crate::clint::mtime();
        let hart = current_hart();
        LOCK_WAIT[hart].fetch_add(t1 - t0, core::sync::atomic::Ordering::Relaxed);
        ShardGuard { guard, acquired: t1, hart, site }
    }

    #[track_caller]
    pub fn try_lock(&self) -> Option<ShardGuard<'_>> {
        let guard = self.inner.try_lock()?;
        Some(ShardGuard { guard, acquired: crate::clint::mtime(), hart: current_hart(), site: core::panic::Location::caller() })
    }

    /// # Safety
    /// Only valid when no guard is alive (used by the boot-time lock reset).
    pub unsafe fn force_unlock(&self) {
        self.inner.force_unlock();
    }
}

impl core::ops::Deref for ShardGuard<'_> {
    type Target = Option<btree::BTree>;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl core::ops::DerefMut for ShardGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for ShardGuard<'_> {
    fn drop(&mut self) {
        let held = crate::clint::mtime() - self.acquired;
        LOCK_HOLD[self.hart].fetch_add(held, core::sync::atomic::Ordering::Relaxed);
        LOCK_ACQ[self.hart].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if held > crate::clint::FREQ / 1000 * 2 {
            if let Some(mut t) = LONG_HOLDS.try_lock() {
                let mut placed = false;
                for slot in t.iter_mut() {
                    match slot {
                        Some((h, loc, total, n)) if *h == self.hart && core::ptr::eq(*loc, self.site) => {
                            *total += held;
                            *n += 1;
                            placed = true;
                            break;
                        }
                        None => {
                            *slot = Some((self.hart, self.site, held, 1));
                            placed = true;
                            break;
                        }
                        _ => {}
                    }
                }
                let _ = placed;
            }
        }
    }
}

pub static SHARDS: [ShardMutex; SHARD_COUNT] = [const { ShardMutex::new() }; SHARD_COUNT];
/// Dedicated B-Tree instance for persistent wallet keys and metadata, physically and logically
/// isolated from the 16 ledger `SHARDS` and the ledger WAL.
pub static WALLET_SHARD: ShardMutex = ShardMutex::new();

pub fn reset_prof() {
    use core::sync::atomic::Ordering::Relaxed;
    for h in 0..8 {
        LOCK_WAIT[h].store(0, Relaxed);
        LOCK_HOLD[h].store(0, Relaxed);
        LOCK_ACQ[h].store(0, Relaxed);
    }
    if let Some(mut t) = LONG_HOLDS.try_lock() {
        *t = [None; 24];
    }
    for counter in bpm::STORAGE_PROF.iter() {
        counter.store(0, Relaxed);
    }
}

pub static SHARD_SIZE_PAGES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Monotonic generation bumped whenever any B-Tree shard is initialized or wiped,
/// allowing in-memory hot frontier caches to self-invalidate in O(1).
pub static STORAGE_GEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// Helper for legacy code or single-shard access
pub fn db_shard(index: usize) -> &'static ShardMutex {
    &SHARDS[index % SHARD_COUNT]
}

pub fn get_shard_index(key: &[u8]) -> usize {
    if key.len() < 2 { return 0; }
    // We use the high 4 bits of the first byte of the actual key (after Table ID) to shard.
    // This provides Prefix Sharding, which allows range scans to work by visiting shards in order.
    (key[1] >> 4) as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    IoError,
}

pub static GLOBAL_STORAGE: Mutex<Option<Arc<Mutex<StorageContext>>>> = Mutex::new(None);

pub enum StorageBackend {
    VirtioBlk(VirtioBlkDevice),
    RamDisk(alloc::vec::Vec<u8>),
}

/// Number of 4 KB pages in the contiguous Bank 0 scatter bounce buffer (`16 * 4 KB = 64 KB`).
pub const DMA_BOUNCE_PAGES: usize = 16;

/// Maximum batch size for multi-page scatter prefetch requests.
pub const MAX_SCATTER_BATCH: usize = 63;

/// Optional storage cache flush hook (no-op on generic VirtIO-blk without volatile write cache).
#[inline]
pub fn flush_device_cache() {}

pub struct StorageContext {
    pub backend: StorageBackend,
    /// 64-byte-aligned 64 KB (`16 x 4 KB`) staging buffer for contiguous multi-page reads into
    /// non-contiguous BufferPool frames.
    dma_bounce: alloc::boxed::Box<[AlignedBlock; DMA_BOUNCE_PAGES]>,
    /// Isolated backing buffer for wallet pages when running on `StorageBackend::RamDisk`
    /// (empty `Vec` with 0 heap allocation on `StorageBackend::VirtioBlk`).
    wallet_ram: alloc::vec::Vec<u8>,
}

pub const STORAGE_BASE_LBA: u64 = 1_048_576; // 512 MB offset to prevent overwriting U-Boot boot partition/SPL
pub const BLOOM_HEADER_LBA: u64 = 524_288;   // 256 MB offset (8 sectors = 4 KB bloom header)
pub const BLOOM_DATA_LBA: u64 = 524_296;     // 256 MB + 4 KB offset (64 MB = 131,072 sectors)

/// Dedicated NVMe LBA region for persistent Wallet B-Tree storage (384 MB offset).
/// Strictly below `STORAGE_BASE_LBA` (512 MB, where the synced ledger + WAL reside) and
/// strictly above the Bloom filter region (`256 MB .. 321 MB + 4 KB`), guaranteeing that
/// wallet operations can NEVER overwrite or collide with a synced ledger.
pub const WALLET_STORAGE_LBA: u64 = 786_432; // 384 MB offset
/// Maximum 4 KB home pages in the dedicated wallet B-Tree region (4,096 pages = 16 MB).
pub const WALLET_MAX_PAGES: usize = 4096;
/// Redo-journal pages immediately following the wallet B-Tree pages (64 pages = 256 KB).
pub const WALLET_JOURNAL_PAGES: usize = 64;
const WALLET_JOURNAL_MAGIC: u64 = 0x5741_4C4C_4A52_4E31; // "WALLJRN1"
const WALLET_JOURNAL_SEED: u64 = 0x5741_4C4C_243F_6A88;

const _: () = assert!(WALLET_STORAGE_LBA >= 657_416);
const _: () = assert!(
    WALLET_STORAGE_LBA + ((WALLET_MAX_PAGES + WALLET_JOURNAL_PAGES) as u64) * 8 <= STORAGE_BASE_LBA
);

fn wallet_journal_checksum(pids: &[u32], pages: &[&[u8; 4096]]) -> u64 {
    let mut h = WALLET_JOURNAL_SEED ^ (pids.len() as u64);
    for &pid in pids {
        h = (h ^ (pid as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= h >> 32;
    }
    for page in pages {
        for w in page.chunks_exact(8) {
            let v = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
            h = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= h >> 32;
        }
    }
    h
}

/// Optional lock-free fast-path hooks (unused on generic VirtIO-blk; callers fall back to `GLOBAL_STORAGE`).
#[inline]
pub fn fast_read_block(_block_id: usize, _buf: &mut [u8; 4096]) -> Option<Result<(), StorageError>> {
    None
}

/// Optional lock-free scatter read hook (unused on generic VirtIO-blk).
///
/// # Safety
/// Every `*mut [u8; 4096]` in `requests` must point to a valid, exclusively owned 4 KB buffer.
#[inline]
pub unsafe fn fast_read_scatter_frames(
    _requests: &[(usize, *mut [u8; 4096])],
) -> Option<Result<(), StorageError>> {
    None
}

/// Optional lock-free contiguous read hook (unused on generic VirtIO-blk).
///
/// # Safety
/// Every `*mut [u8; 4096]` in `dests` must point to a valid, exclusively owned 4 KB buffer.
#[inline]
pub unsafe fn fast_read_contiguous_into_frames(
    _start_block_id: usize,
    _dests: &[*mut [u8; 4096]],
) -> Option<Result<(), StorageError>> {
    None
}

/// Optional lock-free write hook (unused on generic VirtIO-blk).
#[inline]
pub fn fast_write_blocks(_block_id: usize, _buf: &[u8]) -> Option<Result<(), StorageError>> {
    None
}

impl StorageContext {
    pub fn new_virtio(dev: VirtioBlkDevice) -> Self {
        Self {
            backend: StorageBackend::VirtioBlk(dev),
            dma_bounce: alloc::boxed::Box::new([AlignedBlock::new(); DMA_BOUNCE_PAGES]),
            wallet_ram: alloc::vec::Vec::new(),
        }
    }

    pub fn new_ramdisk(size_mb: usize) -> Self {
        let size = size_mb * 1024 * 1024;
        Self {
            backend: StorageBackend::RamDisk(alloc::vec![0; size]),
            dma_bounce: alloc::boxed::Box::new([AlignedBlock::new(); DMA_BOUNCE_PAGES]),
            wallet_ram: alloc::vec::Vec::new(),
        }
    }

    /// Reads a 4 KB page from the isolated wallet storage region (`WALLET_STORAGE_LBA`).
    /// Enforces strict bounds so it can never address `< WALLET_STORAGE_LBA` or `>= STORAGE_BASE_LBA`.
    pub fn read_wallet_block(&mut self, wallet_page_id: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        if wallet_page_id >= WALLET_MAX_PAGES + WALLET_JOURNAL_PAGES || buf.len() < 4096 {
            return Err(StorageError::IoError);
        }
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let lba = WALLET_STORAGE_LBA + (wallet_page_id as u64) * 8;
                if lba < WALLET_STORAGE_LBA || lba + 8 > STORAGE_BASE_LBA {
                    return Err(StorageError::IoError);
                }
                dev.read_sectors(lba, &mut buf[..4096])
                    .map_err(|_| StorageError::IoError)
            }
            StorageBackend::RamDisk(_) => {
                let offset = wallet_page_id * 4096;
                if offset + 4096 <= self.wallet_ram.len() {
                    buf[..4096].copy_from_slice(&self.wallet_ram[offset..offset + 4096]);
                } else {
                    buf[..4096].fill(0);
                }
                Ok(())
            }
        }
    }

    /// Writes a 4 KB page to the isolated wallet storage region (`WALLET_STORAGE_LBA`).
    /// Enforces strict bounds so it can never overwrite the synced ledger (`>= STORAGE_BASE_LBA`)
    /// or boot/Bloom partitions (`< WALLET_STORAGE_LBA`).
    pub fn write_wallet_block(&mut self, wallet_page_id: usize, buf: &[u8]) -> Result<(), StorageError> {
        if wallet_page_id >= WALLET_MAX_PAGES + WALLET_JOURNAL_PAGES || buf.len() < 4096 {
            return Err(StorageError::IoError);
        }
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let lba = WALLET_STORAGE_LBA + (wallet_page_id as u64) * 8;
                if lba < WALLET_STORAGE_LBA || lba + 8 > STORAGE_BASE_LBA {
                    return Err(StorageError::IoError);
                }
                dev.write_sectors(lba, &buf[..4096]).map_err(|_| {
                    tracing::error!("Storage: FAILED to write wallet block {}", wallet_page_id);
                    StorageError::IoError
                })
            }
            StorageBackend::RamDisk(_) => {
                let end = (wallet_page_id + 1) * 4096;
                if self.wallet_ram.len() < end {
                    self.wallet_ram.resize(end, 0);
                }
                let offset = wallet_page_id * 4096;
                self.wallet_ram[offset..end].copy_from_slice(&buf[..4096]);
                Ok(())
            }
        }
    }

    /// Atomically persists dirty wallet B-Tree pages using the dedicated wallet redo journal
    /// (`WALLET_MAX_PAGES .. WALLET_MAX_PAGES + WALLET_JOURNAL_PAGES`), then writes home pages
    /// with `pid > 0` first and `pid == 0` (`MetaData`) last before clearing the journal header.
    pub fn flush_wallet_dirty_pages(
        &mut self,
        pages: &mut [(usize, &[u8; 4096])],
    ) -> Result<(), StorageError> {
        if pages.is_empty() {
            return Ok(());
        }
        // Order `pid > 0` (leaf/internal nodes) before `pid == 0` (B-Tree MetaData).
        pages.sort_unstable_by_key(|&(pid, _)| if pid == 0 { usize::MAX } else { pid });

        let max_batch = WALLET_JOURNAL_PAGES - 1;
        for chunk in pages.chunks(max_batch) {
            let mut pids = [0u32; WALLET_JOURNAL_PAGES];
            let mut slice_refs: alloc::vec::Vec<&[u8; 4096]> = alloc::vec::Vec::with_capacity(chunk.len());
            for (idx, &(pid, data)) in chunk.iter().enumerate() {
                if pid >= WALLET_MAX_PAGES {
                    return Err(StorageError::IoError);
                }
                pids[idx] = pid as u32;
                slice_refs.push(data);
                self.write_wallet_block(WALLET_MAX_PAGES + 1 + idx, data)?;
            }
            let sum = wallet_journal_checksum(&pids[..chunk.len()], &slice_refs);
            let mut hdr = AlignedBlock::new();
            hdr.bytes[0..8].copy_from_slice(&WALLET_JOURNAL_MAGIC.to_le_bytes());
            hdr.bytes[8..12].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            hdr.bytes[16..24].copy_from_slice(&sum.to_le_bytes());
            for (idx, &pid) in pids[..chunk.len()].iter().enumerate() {
                let off = 32 + idx * 4;
                hdr.bytes[off..off + 4].copy_from_slice(&pid.to_le_bytes());
            }
            self.write_wallet_block(WALLET_MAX_PAGES, &hdr.bytes)?;

            for &(pid, data) in chunk {
                self.write_wallet_block(pid, data)?;
            }

            hdr.bytes.fill(0);
            self.write_wallet_block(WALLET_MAX_PAGES, &hdr.bytes)?;
        }
        Ok(())
    }

    /// Recovers any interrupted wallet flush from the dedicated wallet redo journal on boot.
    pub fn recover_wallet_journal(&mut self) -> usize {
        let mut hdr = AlignedBlock::new();
        if self.read_wallet_block(WALLET_MAX_PAGES, &mut hdr.bytes).is_err() {
            return 0;
        }
        let magic = u64::from_le_bytes(hdr.bytes[0..8].try_into().unwrap());
        if magic != WALLET_JOURNAL_MAGIC {
            return 0;
        }
        let count = u32::from_le_bytes(hdr.bytes[8..12].try_into().unwrap()) as usize;
        if count == 0 || count >= WALLET_JOURNAL_PAGES {
            let zero = AlignedBlock::new();
            let _ = self.write_wallet_block(WALLET_MAX_PAGES, &zero.bytes);
            return 0;
        }
        let stored_sum = u64::from_le_bytes(hdr.bytes[16..24].try_into().unwrap());
        let mut pids = alloc::vec![0u32; count];
        for i in 0..count {
            let off = 32 + i * 4;
            let pid = u32::from_le_bytes(hdr.bytes[off..off + 4].try_into().unwrap());
            if (pid as usize) >= WALLET_MAX_PAGES {
                let zero = AlignedBlock::new();
                let _ = self.write_wallet_block(WALLET_MAX_PAGES, &zero.bytes);
                return 0;
            }
            pids[i] = pid;
        }
        let mut blocks = alloc::vec![AlignedBlock::new(); count];
        for i in 0..count {
            if self.read_wallet_block(WALLET_MAX_PAGES + 1 + i, &mut blocks[i].bytes).is_err() {
                return 0;
            }
        }
        let refs: alloc::vec::Vec<&[u8; 4096]> = blocks.iter().map(|b| &b.bytes).collect();
        if wallet_journal_checksum(&pids, &refs) != stored_sum {
            let zero = AlignedBlock::new();
            let _ = self.write_wallet_block(WALLET_MAX_PAGES, &zero.bytes);
            return 0;
        }
        let mut replayed = 0usize;
        for i in 0..count {
            if self.write_wallet_block(pids[i] as usize, &blocks[i].bytes).is_ok() {
                replayed += 1;
            }
        }
        let zero = AlignedBlock::new();
        let _ = self.write_wallet_block(WALLET_MAX_PAGES, &zero.bytes);
        replayed
    }

    pub fn read_block(&mut self, block_id: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        if buf.len() < 4096 {
            return Err(StorageError::IoError);
        }
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let lba = (block_id * 8) as u64 + STORAGE_BASE_LBA;
                dev.read_sectors(lba, &mut buf[..4096])
                    .map_err(|_| StorageError::IoError)
            }
            StorageBackend::RamDisk(vec) => {
                let offset = block_id * 4096;
                if offset + 4096 <= vec.len() {
                    buf.copy_from_slice(&vec[offset..offset + 4096]);
                    Ok(())
                } else {
                    Err(StorageError::IoError)
                }
            }
        }
    }

    /// Reads `dests.len()` (`1..=DMA_BOUNCE_PAGES`) consecutive 4 KB pages starting at `start_block_id`
    /// in a single NVMe command into the Bank 0 bounce buffer and copies each page into its target frame.
    ///
    /// # Safety
    /// Each pointer in `dests` must point to a valid, exclusively owned `[u8; 4096]` frame buffer.
    pub unsafe fn read_contiguous_into_frames(
        &mut self,
        start_block_id: usize,
        dests: &[*mut [u8; 4096]],
    ) -> Result<(), StorageError> {
        let n = dests.len();
        if n == 0 || n > DMA_BOUNCE_PAGES {
            return Err(StorageError::IoError);
        }
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let lba = (start_block_id * 8) as u64 + STORAGE_BASE_LBA;
                let total_bytes = n * 4096;
                let bounce_slice = core::slice::from_raw_parts_mut(
                    self.dma_bounce.as_mut_ptr() as *mut u8,
                    total_bytes,
                );
                dev.read_sectors(lba, bounce_slice)
                    .map_err(|_| StorageError::IoError)?;
                for (i, &dst) in dests.iter().enumerate() {
                    (*dst).copy_from_slice(&self.dma_bounce[i].bytes);
                }
                Ok(())
            }
            StorageBackend::RamDisk(vec) => {
                let offset = start_block_id * 4096;
                let total_bytes = n * 4096;
                if offset + total_bytes <= vec.len() {
                    for (i, &dst) in dests.iter().enumerate() {
                        let p_off = offset + i * 4096;
                        (*dst).copy_from_slice(&vec[p_off..p_off + 4096]);
                    }
                    Ok(())
                } else {
                    Err(StorageError::IoError)
                }
            }
        }
    }

    pub fn write_block(&mut self, block_id: usize, buf: &[u8]) -> Result<(), StorageError> {
        if buf.len() < 4096 {
            return Err(StorageError::IoError);
        }
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let lba = (block_id * 8) as u64 + STORAGE_BASE_LBA;
                dev.write_sectors(lba, &buf[..4096]).map_err(|_| {
                    tracing::error!("Storage: FAILED to write block {}", block_id);
                    StorageError::IoError
                })
            }
            StorageBackend::RamDisk(vec) => {
                let offset = block_id * 4096;
                if offset + 4096 <= vec.len() {
                    vec[offset..offset + 4096].copy_from_slice(buf);
                    Ok(())
                } else {
                    tracing::error!("Storage: FAILED to write RAM block {}", block_id);
                    Err(StorageError::IoError)
                }
            }
        }
    }

    /// Pages transferred per device command by the multi-page helpers (128 KB).
    const IO_CHUNK_PAGES: usize = 32;

    /// Reads `buf.len() / 4096` consecutive pages starting at `block_id`.
    /// `buf` must be a multiple of 4096 bytes and 64-byte aligned (e.g. a slice of `AlignedBlock`s).
    pub fn read_blocks(&mut self, block_id: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        debug_assert!(buf.len() % 4096 == 0 && (buf.as_ptr() as usize) % 64 == 0);
        for (i, chunk) in buf.chunks_mut(Self::IO_CHUNK_PAGES * 4096).enumerate() {
            let first = block_id + i * Self::IO_CHUNK_PAGES;
            match &mut self.backend {
                StorageBackend::VirtioBlk(dev) => {
                    let lba = (first * 8) as u64 + STORAGE_BASE_LBA;
                    dev.read_sectors(lba, chunk)
                        .map_err(|_| StorageError::IoError)?;
                }
                StorageBackend::RamDisk(vec) => {
                    let offset = first * 4096;
                    if offset + chunk.len() > vec.len() {
                        return Err(StorageError::IoError);
                    }
                    chunk.copy_from_slice(&vec[offset..offset + chunk.len()]);
                }
            }
        }
        Ok(())
    }

    /// Writes `buf.len() / 4096` consecutive pages starting at `block_id` (same alignment rules).
    pub fn write_blocks(&mut self, block_id: usize, buf: &[u8]) -> Result<(), StorageError> {
        debug_assert!(buf.len() % 4096 == 0 && (buf.as_ptr() as usize) % 64 == 0);
        for (i, chunk) in buf.chunks(Self::IO_CHUNK_PAGES * 4096).enumerate() {
            let first = block_id + i * Self::IO_CHUNK_PAGES;
            match &mut self.backend {
                StorageBackend::VirtioBlk(dev) => {
                    let lba = (first * 8) as u64 + STORAGE_BASE_LBA;
                    if dev.write_sectors(lba, chunk).is_err() {
                        tracing::error!("Storage: FAILED to write {} pages at {}", chunk.len() / 4096, first);
                        return Err(StorageError::IoError);
                    }
                }
                StorageBackend::RamDisk(vec) => {
                    let offset = first * 4096;
                    if offset + chunk.len() > vec.len() {
                        return Err(StorageError::IoError);
                    }
                    vec[offset..offset + chunk.len()].copy_from_slice(chunk);
                }
            }
        }
        Ok(())
    }

    pub fn capacity(&self) -> u64 {
        match &self.backend {
            StorageBackend::VirtioBlk(dev) => {
                let total = dev.capacity_sectors();
                if total > STORAGE_BASE_LBA {
                    total - STORAGE_BASE_LBA
                } else {
                    0
                }
            }
            StorageBackend::RamDisk(vec) => (vec.len() / 512) as u64,
        }
    }

    /// Reads `buf.len() / 512` raw 512-byte sectors starting at `lba` on VirtIO block storage.
    pub fn read_raw_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), StorageError> {
        debug_assert!(buf.len() % 4096 == 0 && (buf.as_ptr() as usize) % 64 == 0);
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                for (i, chunk) in buf.chunks_mut(Self::IO_CHUNK_PAGES * 4096).enumerate() {
                    let cur_lba = lba + (i * Self::IO_CHUNK_PAGES * 8) as u64;
                    dev.read_sectors(cur_lba, chunk)
                        .map_err(|_| StorageError::IoError)?;
                }
                Ok(())
            }
            StorageBackend::RamDisk(_) => Err(StorageError::IoError),
        }
    }

    /// Writes `buf.len() / 512` raw 512-byte sectors starting at `lba` on VirtIO block storage.
    pub fn write_raw_lba(&mut self, lba: u64, buf: &[u8]) -> Result<(), StorageError> {
        debug_assert!(buf.len() % 4096 == 0 && (buf.as_ptr() as usize) % 64 == 0);
        match &mut self.backend {
            StorageBackend::VirtioBlk(dev) => {
                for (i, chunk) in buf.chunks(Self::IO_CHUNK_PAGES * 4096).enumerate() {
                    let cur_lba = lba + (i * Self::IO_CHUNK_PAGES * 8) as u64;
                    dev.write_sectors(cur_lba, chunk)
                        .map_err(|_| StorageError::IoError)?;
                }
                Ok(())
            }
            StorageBackend::RamDisk(_) => Err(StorageError::IoError),
        }
    }
}

/// Persists every dirty page of every shard atomically through the write-ahead log.
pub fn flush_all_shards() {
    let _ = wal::checkpoint();
}

pub fn init_storage() {
    tracing::debug!("[storage] Probing VirtIO MMIO block device...");

    if let Some(dev) = VirtioBlkDevice::probe_and_init() {
        let storage = StorageContext::new_virtio(dev);
        init_shards(storage);
    } else {
        tracing::warn!("[storage] No VirtIO-blk device found. Allocating 128 MB RAM Disk!");
        let storage = StorageContext::new_ramdisk(128);
        init_shards(storage);
    }
}

const STORAGE_MAGIC: u64 = 0x5348415244534834; // "SHARDSH4": header v4 (slotted-page B-Tree + embedded successor)
const HEADER_PAGE: usize = 0;

fn write_header(
    storage: &mut StorageContext,
    shard_size: usize,
    wal_epoch: u64,
    wal_base: usize,
    wal_pages: usize,
) -> Result<(), StorageError> {
    let mut h = AlignedBlock::new();
    h.bytes[0..8].copy_from_slice(&STORAGE_MAGIC.to_le_bytes());
    h.bytes[8..16].copy_from_slice(&(shard_size as u64).to_le_bytes());
    h.bytes[16..20].copy_from_slice(&(SHARD_COUNT as u32).to_le_bytes());
    h.bytes[24..32].copy_from_slice(&wal_epoch.to_le_bytes());
    h.bytes[32..40].copy_from_slice(&(wal_base as u64).to_le_bytes());
    h.bytes[40..48].copy_from_slice(&(wal_pages as u64).to_le_bytes());
    storage.write_block(HEADER_PAGE, &h.bytes)
}

fn init_shards(mut storage: StorageContext) {
    let capacity_sectors = storage.capacity();
    let total_pages = (capacity_sectors / 8) as usize;
    tracing::info!(
        "[storage] Drive Capacity: {} MB ({} pages)",
        total_pages * 4 / 1024,
        total_pages
    );

    // Read header from Page 0
    let mut header_data = AlignedBlock::new();
    let _ = storage.read_block(HEADER_PAGE, &mut header_data.bytes);

    let magic = u64::from_le_bytes(header_data.bytes[0..8].try_into().unwrap());
    let mut shard_size = 0usize;
    let mut wal_epoch = 0u64;
    let mut wal_base = 0usize;
    let mut wal_pages = 0usize;
    if magic == STORAGE_MAGIC {
        shard_size = u64::from_le_bytes(header_data.bytes[8..16].try_into().unwrap()) as usize;
        wal_epoch = u64::from_le_bytes(header_data.bytes[24..32].try_into().unwrap());
        wal_base = u64::from_le_bytes(header_data.bytes[32..40].try_into().unwrap()) as usize;
        wal_pages = u64::from_le_bytes(header_data.bytes[40..48].try_into().unwrap()) as usize;
    }

    let layout_ok = shard_size != 0
        && wal_base == 1 + SHARD_COUNT * (shard_size + 1)
        && wal_pages >= 64
        && wal_pages % 2 == 0
        && wal_base + wal_pages <= total_pages;

    if !layout_ok {
        // First time initialisation, old header format, or invalid header: lay out
        // [header | 16 shards | WAL] and clear every shard's metadata page so stale data from a
        // previous layout is never interpreted as a B-tree.
        // WAL: up to 256 MB (two 128 MB areas), at most 1/8 of a small device.
        wal_pages = core::cmp::min(wal::WAL_PAGES, (total_pages / 8) & !1);
        if wal_pages < 64 || total_pages <= 1 + wal_pages + 2 * SHARD_COUNT {
            tracing::error!("[storage] Drive too small for WAL layout!");
            return;
        }
        shard_size = (total_pages - 1 - wal_pages) / SHARD_COUNT - 1;
        wal_base = 1 + SHARD_COUNT * (shard_size + 1);
        wal_epoch = 1;
        tracing::info!("[storage] Initializing new storage header (WAL layout)...");

        let zero = AlignedBlock::new();
        let _ = storage.write_raw_lba(BLOOM_HEADER_LBA, &zero.bytes);
        for i in 0..SHARD_COUNT {
            let base_page = 1 + i * (shard_size + 1);
            let _ = storage.write_block(base_page, &zero.bytes);
        }
        // Invalidate any stale WAL by writing the (new) header with a fresh epoch.
        if write_header(&mut storage, shard_size, wal_epoch, wal_base, wal_pages).is_err() {
            tracing::error!("[storage] FAILED to write header");
        }
    } else {
        // Crash recovery: re-apply the last committed WAL batch (idempotent), then start a new
        // epoch so every previous batch becomes invalid before any direct write happens.
        let replayed = wal::recover(&mut storage, wal_base, wal_pages / 2, wal_epoch);
        tracing::info!("[storage] WAL recovery: replayed pages={}", replayed);
        wal_epoch += 1;
        if write_header(&mut storage, shard_size, wal_epoch, wal_base, wal_pages).is_err() {
            tracing::error!("[storage] FAILED to write header");
        }
    }

    SHARD_SIZE_PAGES.store(shard_size, core::sync::atomic::Ordering::SeqCst);

    let high_dram_end = bpm::HIGH_DRAM_BASE + SHARD_COUNT * bpm::HIGH_DRAM_MAX_FRAMES * bpm::BLOCK_SIZE;
    let use_high_dram = crate::trap::probe_rw_u64(bpm::HIGH_DRAM_BASE)
        && crate::trap::probe_rw_u64(bpm::HIGH_DRAM_BASE + (high_dram_end - bpm::HIGH_DRAM_BASE) / 2)
        && crate::trap::probe_rw_u64(high_dram_end - 8);

    if use_high_dram {
        tracing::info!(
            "[storage] High DRAM verified ({}, {} MB Sector Cache enabled, {} frames/shard)",
            crate::soc::SOC_NAME,
            (SHARD_COUNT * bpm::HIGH_DRAM_TARGET_FRAMES * bpm::BLOCK_SIZE) / (1024 * 1024),
            bpm::HIGH_DRAM_TARGET_FRAMES
        );
    } else {
        tracing::info!("[storage] Using Base Heap Sector Cache (640 MB, 10240 frames/shard)");
    }

    let shared_storage = Arc::new(Mutex::new(storage));
    *GLOBAL_STORAGE.lock() = Some(shared_storage.clone());
    wal::init(wal_base, wal_pages / 2, wal_epoch);

    for i in 0..SHARD_COUNT {
        // Shards start at Page 1 to avoid colliding with the header
        let base_page = 1 + (i * (shard_size + 1));
        let mut bpm = if use_high_dram {
            bpm::BufferPool::new_high_dram(shared_storage.clone(), i, base_page)
        } else {
            let mut pool = bpm::BufferPool::new(shared_storage.clone(), 10240, base_page);
            pool.set_shard_index(i);
            pool
        };
        bpm.set_shard_index(i);
        let btree = btree::BTree::new(bpm);
        *SHARDS[i].lock() = Some(btree);
    }

    init_wallet_storage(shared_storage);
}

/// Initializes the dedicated `WALLET_SHARD` B-Tree in the isolated `WALLET_STORAGE_LBA` region
/// (`384 MB` offset, strictly below `STORAGE_BASE_LBA = 512 MB`).
pub fn init_wallet_storage(shared_storage: Arc<Mutex<StorageContext>>) {
    let _ = wallet_crypto::hardware_wallet_key();
    let replayed = shared_storage.lock().recover_wallet_journal();
    if replayed > 0 {
        tracing::info!("[storage] Wallet journal recovery: replayed pages={}", replayed);
    }
    let wallet_bpm = bpm::BufferPool::new_wallet(shared_storage, 64);
    let wallet_btree = btree::BTree::new_with_max_pages(wallet_bpm, WALLET_MAX_PAGES);
    *WALLET_SHARD.lock() = Some(wallet_btree);
}

pub fn process_delegated_requests() {}
