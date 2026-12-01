//! Bare-Metal Multi-Queue (`QD=64`) PCIe NVMe PRP Driver for SpacemiT K1 / Ky X1.
//!
//! Hardware architecture (`Ky_X1_Chip_Manual.txt` §2.7.1, `x1.dtsi`, `pcie_dw_x1.c`, `nvme.c`):
//! - U-Boot initializes the DesignWare PCIe Gen2 ×2 Root Complex (`pcie1_rc` @ `0xca40_0000`,
//!   outbound MEM `0x9020_0000+`) and brings the M.2 NVMe controller up to `CSTS.RDY == 1`.
//! - U-Boot's built-in `nvme.c` hardcodes `NVME_Q_DEPTH = 2` on a single I/O queue behind a global
//!   syscall lock, limiting random 4 KB B-Tree leaf reads to `QD=1` (`~108 µs/read` = `~9.2k IOPS`).
//! - `try_init()` resolves the live `BAR0` MMIO base directly from U-Boot's `struct blk_desc` cookie
//!   (`dd->bdev -> ns->dev -> ndev->bar`, avoiding any speculative reads to clock-gated PCIe ports),
//!   performs a clean NVMe Controller Level Reset (`CC.EN = 0 -> 1` while preserving PCIe PHY/link/BAR0),
//!   and configures a 16-deep Admin Queue plus up to **4 lock-free I/O SQ/CQ pairs (`QD=64` each)**:
//!   - `Queue 0` (`QID = 1`): Hart 6 (`Stripe 0: Shards 0..4` reads)
//!   - `Queue 1` (`QID = 2`): Hart 5 (`Stripe 1: Shards 5..10` reads)
//!   - `Queue 2` (`QID = 3`): Harts 4 & 7 (`Stripe 2: Shards 11..15` reads)
//!   - `Queue 3` (`QID = 4`): Hart 7 Async WAL / Home-Page Writes & Misc Harts (`0..3`)
//! - Uses static 4096-byte-aligned `.bss` Bank 0 (`< 0x8000_0000`) DMA rings and per-queue bounce
//!   windows (`IO_BOUNCE_PAGES`, `256 KB`/queue) for High DRAM Bank 1 (`0x1_0000_0000+`) frames,
//!   enforces non-coherent RISC-V `Zicbom` cache maintenance (`cbo.flush` / `cbo.inval` + `fence iorw, iorw`),
//!   and runs boot-time byte-for-byte Bank 0 + `QD=8` High-DRAM scatter self-tests before activating
//!   (automatically restoring U-Boot's original NVMe queues if any step fails).

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;

use crate::storage::{AlignedBlock, StorageError, HIGH_DRAM_THRESHOLD};

#[cfg(target_arch = "riscv64")]
const CACHE_LINE_BYTES: usize = 64;
const NVME_PAGE_SIZE: usize = 4096;

const ADMIN_Q_DEPTH: usize = 16;
pub const MAX_IO_QUEUES: usize = 4;
pub const IO_Q_MAX_DEPTH: usize = 64;
/// Maximum scatter 4 KB reads submitted per single doorbell (`q_depth - 1`).
pub const MAX_SCATTER_BATCH: usize = IO_Q_MAX_DEPTH - 1;

// U-Boot `struct blk_desc` -> `struct udevice` -> `struct nvme_ns` -> `struct nvme_dev` byte offsets
// (verified against compiled `u-boot-orangepi-k1/drivers/block/blk-uclass.o` & `drivers/nvme/nvme.o`).
const UBOOT_BLK_DESC_BDEV_OFF: usize = 128;
const UBOOT_UDEVICE_UCLASS_PLAT_OFF: usize = 32;
const UBOOT_UDEVICE_PARENT_OFF: usize = 48;
const UBOOT_UDEVICE_PRIV_OFF: usize = 56;
const UBOOT_NVME_NS_DEV_OFF: usize = 16;
const UBOOT_NVME_DEV_UDEV_OFF: usize = 0;
const UBOOT_NVME_DEV_QUEUES_OFF: usize = 24;
const UBOOT_NVME_DEV_CTRL_CFG_OFF: usize = 64;
const UBOOT_NVME_DEV_BAR_OFF: usize = 72;
const UBOOT_NVMEQ_SQ_CMDS_OFF: usize = 8;
const UBOOT_NVMEQ_CQES_OFF: usize = 16;
const UBOOT_NVMEQ_Q_DEPTH_OFF: usize = 32;
const UBOOT_NVMEQ_SQ_TAIL_OFF: usize = 38;
const UBOOT_NVMEQ_CQ_HEAD_OFF: usize = 40;
const UBOOT_NVMEQ_CQ_PHASE_OFF: usize = 44;

// NVMe BAR0 MMIO byte offsets (NVMe Base Spec §3.1).
const BAR_CAP: usize = 0x00;
const BAR_VS: usize = 0x08;
const BAR_CC: usize = 0x14;
const BAR_CSTS: usize = 0x1C;
const BAR_AQA: usize = 0x24;
const BAR_ASQ: usize = 0x28;
const BAR_ACQ: usize = 0x30;
const BAR_DBS: usize = 0x1000;

// NVMe CC / CSTS bits.
const NVME_CC_ENABLE: u32 = 1 << 0;
const NVME_CC_CSS_NVM: u32 = 0 << 4;
const NVME_CC_ARB_RR: u32 = 0 << 11;
const NVME_CC_SHN_NONE: u32 = 0 << 14;
const NVME_CC_SHN_MASK: u32 = 3 << 14;
const NVME_CC_IOSQES: u32 = 6 << 16; // 2^6 = 64B SQ entry
const NVME_CC_IOCQES: u32 = 4 << 20; // 2^4 = 16B CQ entry
const NVME_CSTS_RDY: u32 = 1 << 0;
const NVME_CSTS_CFS: u32 = 1 << 1;

// NVMe Admin opcodes.
const NVME_ADMIN_CREATE_SQ: u8 = 0x01;
const NVME_ADMIN_CREATE_CQ: u8 = 0x05;
const NVME_ADMIN_IDENTIFY: u8 = 0x06;
const NVME_ADMIN_SET_FEATURES: u8 = 0x09;

// NVMe I/O opcodes.
const NVME_CMD_FLUSH: u8 = 0x00;
const NVME_CMD_WRITE: u8 = 0x01;
const NVME_CMD_READ: u8 = 0x02;

// Queue flags & feature IDs.
const NVME_QUEUE_PHYS_CONTIG: u16 = 1 << 0;
const NVME_CQ_IRQ_ENABLED: u16 = 1 << 1;
const NVME_SQ_PRIO_MEDIUM: u16 = 2 << 1;
const NVME_FEAT_NUM_QUEUES: u32 = 0x07;

/// 64-byte NVMe Submission Queue Entry (`IOSQES = 6`).
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct NvmeSqe {
    opcode: u8,
    flags: u8,
    command_id: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

impl NvmeSqe {
    const fn zeroed() -> Self {
        Self {
            opcode: 0,
            flags: 0,
            command_id: 0,
            nsid: 0,
            cdw2: 0,
            cdw3: 0,
            metadata: 0,
            prp1: 0,
            prp2: 0,
            cdw10: 0,
            cdw11: 0,
            cdw12: 0,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
        }
    }
}

/// 16-byte NVMe Completion Queue Entry (`IOCQES = 4`).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct NvmeCqe {
    result: u32,
    rsvd: u32,
    sq_head: u16,
    sq_id: u16,
    command_id: u16,
    status: u16,
}

impl NvmeCqe {
    const fn zeroed() -> Self {
        Self {
            result: 0,
            rsvd: 0,
            sq_head: 0,
            sq_id: 0,
            command_id: 0,
            status: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<NvmeSqe>() == 64);
const _: () = assert!(core::mem::size_of::<NvmeCqe>() == 16);

#[repr(C, align(4096))]
struct AlignedSqPage {
    entries: [NvmeSqe; IO_Q_MAX_DEPTH],
}

#[repr(C, align(4096))]
struct AlignedCqPage {
    entries: [NvmeCqe; IO_Q_MAX_DEPTH],
    _pad: [u8; NVME_PAGE_SIZE - IO_Q_MAX_DEPTH * 16],
}

#[repr(C, align(4096))]
struct AlignedPrpPage {
    prps: [u64; NVME_PAGE_SIZE / 8],
}

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
struct AlignedPage4K {
    bytes: [u8; NVME_PAGE_SIZE],
}

const _: () = assert!(core::mem::size_of::<AlignedPage4K>() == NVME_PAGE_SIZE);
const _: () = assert!(core::mem::align_of::<AlignedPage4K>() == NVME_PAGE_SIZE);

// Static `.bss` DMA rings & per-queue bounce windows in Bank 0 (`< 0x8000_0000`),
// guaranteed 4096-byte page-aligned so PCIe DMA never touches High DRAM Bank 1 (`>= 0x1_0000_0000`).
static mut ADMIN_SQ_PAGE: AlignedSqPage = AlignedSqPage {
    entries: [NvmeSqe::zeroed(); IO_Q_MAX_DEPTH],
};
static mut ADMIN_CQ_PAGE: AlignedCqPage = AlignedCqPage {
    entries: [NvmeCqe::zeroed(); IO_Q_MAX_DEPTH],
    _pad: [0u8; NVME_PAGE_SIZE - IO_Q_MAX_DEPTH * 16],
};
static mut ADMIN_SCRATCH: AlignedPage4K = AlignedPage4K {
    bytes: [0u8; NVME_PAGE_SIZE],
};
static mut IO_SQ_PAGES: [AlignedSqPage; MAX_IO_QUEUES] = [const {
    AlignedSqPage {
        entries: [NvmeSqe::zeroed(); IO_Q_MAX_DEPTH],
    }
}; MAX_IO_QUEUES];
static mut IO_CQ_PAGES: [AlignedCqPage; MAX_IO_QUEUES] = [const {
    AlignedCqPage {
        entries: [NvmeCqe::zeroed(); IO_Q_MAX_DEPTH],
        _pad: [0u8; NVME_PAGE_SIZE - IO_Q_MAX_DEPTH * 16],
    }
}; MAX_IO_QUEUES];
static mut IO_PRP_PAGES: [AlignedPrpPage; MAX_IO_QUEUES] = [const {
    AlignedPrpPage {
        prps: [0u64; NVME_PAGE_SIZE / 8],
    }
}; MAX_IO_QUEUES];
static mut IO_BOUNCE_PAGES: [[AlignedPage4K; IO_Q_MAX_DEPTH]; MAX_IO_QUEUES] = [const {
    [AlignedPage4K {
        bytes: [0u8; NVME_PAGE_SIZE],
    }; IO_Q_MAX_DEPTH]
}; MAX_IO_QUEUES];

static NVME_ACTIVE: AtomicBool = AtomicBool::new(false);
static NVME_NUM_IO_QUEUES: AtomicUsize = AtomicUsize::new(0);
static NVME_LBA_SHIFT: AtomicUsize = AtomicUsize::new(9);
static NVME_MAX_XFER_BYTES: AtomicUsize = AtomicUsize::new(128 * 1024);
static NVME_NSID: AtomicUsize = AtomicUsize::new(1);
static NVME_VWC: AtomicBool = AtomicBool::new(false);

struct NvmeQueueState {
    ready: bool,
    qid: u16,
    q_depth: u16,
    sq_tail: u16,
    cq_head: u16,
    cq_phase: u16,
    cmd_seq: u16,
    sq_ptr: *mut NvmeSqe,
    cq_ptr: *const NvmeCqe,
    prp_ptr: *mut u64,
    bounce_ptr: *mut AlignedPage4K,
    sq_db_addr: usize,
    cq_db_addr: usize,
}

// SAFETY: Every `NvmeQueueState` owns disjoint `.bss` SQ/CQ/PRP/bounce pages and a distinct NVMe
// doorbell register pair, and is exclusively mutated while holding its per-queue `spin::Mutex`.
unsafe impl Send for NvmeQueueState {}

impl NvmeQueueState {
    const fn empty() -> Self {
        Self {
            ready: false,
            qid: 0,
            q_depth: 0,
            sq_tail: 0,
            cq_head: 0,
            cq_phase: 1,
            cmd_seq: 0,
            sq_ptr: core::ptr::null_mut(),
            cq_ptr: core::ptr::null(),
            prp_ptr: core::ptr::null_mut(),
            bounce_ptr: core::ptr::null_mut(),
            sq_db_addr: 0,
            cq_db_addr: 0,
        }
    }
}

#[repr(align(64))]
struct CacheAlignedQueue(Mutex<NvmeQueueState>);

static ADMIN_QUEUE: Mutex<NvmeQueueState> = Mutex::new(NvmeQueueState::empty());
static IO_QUEUES: [CacheAlignedQueue; MAX_IO_QUEUES] =
    [const { CacheAlignedQueue(Mutex::new(NvmeQueueState::empty())) }; MAX_IO_QUEUES];

#[inline(always)]
fn io_fence() {
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `fence iorw, iorw` orders all prior memory and MMIO reads/writes before subsequent ones.
        unsafe {
            core::arch::asm!("fence iorw, iorw", options(nostack, preserves_flags));
        }
    }
}

/// Writes back and invalidates all 64-byte CPU cache lines covering `[addr, addr + len)` via `Zicbom`.
#[inline]
fn dcache_flush_range(addr: usize, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "riscv64")]
    {
        let start = addr & !(CACHE_LINE_BYTES - 1);
        let end = (addr.saturating_add(len).saturating_add(CACHE_LINE_BYTES - 1))
            & !(CACHE_LINE_BYTES - 1);
        let mut cur = start;
        // SAFETY: `cbo.flush 0(rs1)` is a standard RISC-V `Zicbom` cache-block writeback+invalidate
        // instruction enabled in S-mode on SpacemiT K1 (`Makefile` `-C target-feature=+zicbom`).
        unsafe {
            while cur < end {
                core::arch::asm!("cbo.flush 0({0})", in(reg) cur, options(nostack, preserves_flags));
                cur += CACHE_LINE_BYTES;
            }
            core::arch::asm!("fence iorw, iorw", options(nostack, preserves_flags));
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = addr;
    }
}

/// Invalidates all 64-byte CPU cache lines covering `[addr, addr + len)` via `Zicbom` after DMA read.
#[inline]
fn dcache_inval_range(addr: usize, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "riscv64")]
    {
        let start = addr & !(CACHE_LINE_BYTES - 1);
        let end = (addr.saturating_add(len).saturating_add(CACHE_LINE_BYTES - 1))
            & !(CACHE_LINE_BYTES - 1);
        let mut cur = start;
        // SAFETY: Caller guarantees `[start, end)` lies inside a 4KB-aligned DMA buffer or CQ page
        // that was flushed prior to DMA submission, so no unrelated dirty CPU bytes share these lines.
        unsafe {
            while cur < end {
                core::arch::asm!("cbo.inval 0({0})", in(reg) cur, options(nostack, preserves_flags));
                cur += CACHE_LINE_BYTES;
            }
            core::arch::asm!("fence iorw, iorw", options(nostack, preserves_flags));
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = addr;
    }
}

#[inline(always)]
unsafe fn read_reg32(bar0: usize, off: usize) -> u32 {
    let v = core::ptr::read_volatile((bar0 + off) as *const u32);
    io_fence();
    v
}

#[inline(always)]
unsafe fn write_reg32(bar0: usize, off: usize, val: u32) {
    io_fence();
    core::ptr::write_volatile((bar0 + off) as *mut u32, val);
    io_fence();
}

/// Per NVMe Base Spec §3.1 (`nvme_readq` in U-Boot `nvme.h`), 64-bit registers are read as two 32-bit dwords.
#[inline(always)]
unsafe fn read_reg64(bar0: usize, off: usize) -> u64 {
    let lo = read_reg32(bar0, off) as u64;
    let hi = read_reg32(bar0, off + 4) as u64;
    lo | (hi << 32)
}

/// Per NVMe Base Spec §3.1 (`nvme_writeq` in U-Boot `nvme.h`), 64-bit address registers are written low-dword first.
#[inline(always)]
unsafe fn write_reg64(bar0: usize, off: usize, val: u64) {
    write_reg32(bar0, off, val as u32);
    write_reg32(bar0, off + 4, (val >> 32) as u32);
}

#[inline(always)]
fn wait_csts(bar0: usize, mask: u32, expected: u32, timeout_ms: u64) -> bool {
    let start = crate::clint::mtime();
    let budget = (crate::clint::FREQ / 1000).saturating_mul(timeout_ms.max(100));
    loop {
        // SAFETY: `bar0` was validated against U-Boot's live `ndev->bar` and `trap::probe_read_u32`.
        let csts = unsafe { read_reg32(bar0, BAR_CSTS) };
        if (csts & mask) == expected {
            return true;
        }
        if crate::clint::mtime().wrapping_sub(start) > budget {
            return false;
        }
        core::hint::spin_loop();
    }
}

impl NvmeQueueState {
    unsafe fn init_ring(
        &mut self,
        qid: u16,
        q_depth: u16,
        sq_ptr: *mut NvmeSqe,
        cq_ptr: *mut NvmeCqe,
        prp_ptr: *mut u64,
        bounce_ptr: *mut AlignedPage4K,
        bar0: usize,
        db_stride_bytes: usize,
    ) {
        for i in 0..(q_depth as usize) {
            core::ptr::write(sq_ptr.add(i), NvmeSqe::zeroed());
            core::ptr::write(cq_ptr.add(i), NvmeCqe::zeroed());
        }
        dcache_flush_range(sq_ptr as usize, (q_depth as usize) * 64);
        dcache_flush_range(cq_ptr as usize, NVME_PAGE_SIZE);
        if !prp_ptr.is_null() {
            core::ptr::write_bytes(prp_ptr, 0, NVME_PAGE_SIZE / 8);
            dcache_flush_range(prp_ptr as usize, NVME_PAGE_SIZE);
        }

        let sq_db = bar0 + BAR_DBS + (qid as usize) * 2 * db_stride_bytes;
        let cq_db = sq_db + db_stride_bytes;
        self.ready = true;
        self.qid = qid;
        self.q_depth = q_depth;
        self.sq_tail = 0;
        self.cq_head = 0;
        self.cq_phase = 1;
        self.cmd_seq = 1;
        self.sq_ptr = sq_ptr;
        self.cq_ptr = cq_ptr as *const NvmeCqe;
        self.prp_ptr = prp_ptr;
        self.bounce_ptr = bounce_ptr;
        self.sq_db_addr = sq_db;
        self.cq_db_addr = cq_db;
    }

    /// Populates `prp1` and `prp2` (using `self.prp_ptr` when `total_len` spans > 2 4KB pages).
    #[inline]
    unsafe fn setup_prps(&mut self, mut dma_addr: u64, total_len: usize) -> Result<(u64, u64), StorageError> {
        let prp1 = dma_addr;
        let offset = (dma_addr as usize) & (NVME_PAGE_SIZE - 1);
        let first_bytes = NVME_PAGE_SIZE - offset;
        if total_len <= first_bytes {
            return Ok((prp1, 0));
        }
        let rem = total_len - first_bytes;
        dma_addr += first_bytes as u64;
        if rem <= NVME_PAGE_SIZE {
            return Ok((prp1, dma_addr));
        }
        let nprps = (rem + NVME_PAGE_SIZE - 1) / NVME_PAGE_SIZE;
        if self.prp_ptr.is_null() || nprps > (NVME_PAGE_SIZE / 8) {
            return Err(StorageError::IoError);
        }
        for i in 0..nprps {
            core::ptr::write(self.prp_ptr.add(i), (dma_addr + (i * NVME_PAGE_SIZE) as u64).to_le());
        }
        dcache_flush_range(self.prp_ptr as usize, nprps * 8);
        Ok((prp1, self.prp_ptr as u64))
    }

    /// Submits one command and polls synchronously for its completion (`timeout_ms`).
    unsafe fn submit_sync(&mut self, mut cmd: NvmeSqe, timeout_ms: u64) -> Result<u32, StorageError> {
        let cid = self.cmd_seq;
        self.cmd_seq = self.cmd_seq.wrapping_add(1);
        cmd.command_id = cid.to_le();

        let tail = self.sq_tail as usize;
        let sqe_addr = self.sq_ptr.add(tail);
        core::ptr::write(sqe_addr, cmd);
        dcache_flush_range(sqe_addr as usize, 64);

        let next_tail = if self.sq_tail + 1 >= self.q_depth {
            0
        } else {
            self.sq_tail + 1
        };
        self.sq_tail = next_tail;
        core::ptr::write_volatile(self.sq_db_addr as *mut u32, next_tail as u32);
        io_fence();

        let start = crate::clint::mtime();
        let budget = (crate::clint::FREQ / 1000).saturating_mul(timeout_ms.max(50));
        let head = self.cq_head as usize;
        let cqe_ptr = self.cq_ptr.add(head);
        let status: u16;
        loop {
            dcache_inval_range(cqe_ptr as usize, 16);
            let s = u16::from_le(core::ptr::read_volatile(&(*cqe_ptr).status));
            if (s & 1) == self.cq_phase {
                status = s;
                break;
            }
            if crate::clint::mtime().wrapping_sub(start) > budget {
                return Err(StorageError::IoError);
            }
            core::hint::spin_loop();
        }

        let res = u32::from_le(core::ptr::read_volatile(&(*cqe_ptr).result));
        let next_head = if self.cq_head + 1 >= self.q_depth {
            self.cq_phase ^= 1;
            0
        } else {
            self.cq_head + 1
        };
        self.cq_head = next_head;
        core::ptr::write_volatile(self.cq_db_addr as *mut u32, next_head as u32);
        io_fence();

        if (status >> 1) != 0 {
            Err(StorageError::IoError)
        } else {
            Ok(res)
        }
    }

    /// Submits `count` (`1..=MAX_SCATTER_BATCH`) 4 KB read commands into the SQ, rings the SQ
    /// doorbell **once**, polls all `count` completions (supporting out-of-order NVMe completion),
    /// and rings the CQ doorbell **once**.
    unsafe fn submit_read_4k_batch(
        &mut self,
        nsid: u32,
        lba_shift: usize,
        batch_lbas_512: &[u64],
        dma_addrs: &[u64],
        timeout_ms: u64,
    ) -> Result<(), StorageError> {
        let count = batch_lbas_512.len();
        if count == 0 {
            return Ok(());
        }
        debug_assert!(count <= MAX_SCATTER_BATCH && (count as u16) < self.q_depth);

        let shift_from_512 = lba_shift.saturating_sub(9);
        let nlb_minus_1 = ((8u32 >> shift_from_512).saturating_sub(1)) & 0xFFFF;
        let epoch_hi = (self.cmd_seq & 0xFF) << 8;
        self.cmd_seq = self.cmd_seq.wrapping_add(1);
        let page_mask = (NVME_PAGE_SIZE as u64) - 1;

        let mut tail = self.sq_tail;
        for i in 0..count {
            let dma = dma_addrs[i];
            dcache_flush_range(dma as usize, NVME_PAGE_SIZE);

            let slba = batch_lbas_512[i] >> shift_from_512;
            let prp2 = if (dma & page_mask) == 0 {
                0
            } else {
                ((dma & !page_mask) + (NVME_PAGE_SIZE as u64)).to_le()
            };

            let mut cmd = NvmeSqe::zeroed();
            cmd.opcode = NVME_CMD_READ;
            cmd.command_id = (epoch_hi | (i as u16)).to_le();
            cmd.nsid = nsid.to_le();
            cmd.prp1 = dma.to_le();
            cmd.prp2 = prp2;
            cmd.cdw10 = (slba as u32).to_le();
            cmd.cdw11 = ((slba >> 32) as u32).to_le();
            cmd.cdw12 = nlb_minus_1.to_le();

            let sqe_addr = self.sq_ptr.add(tail as usize);
            core::ptr::write(sqe_addr, cmd);
            dcache_flush_range(sqe_addr as usize, 64);

            tail = if tail + 1 >= self.q_depth { 0 } else { tail + 1 };
        }

        // Single SQ doorbell write for all `count` queued 4 KB read commands!
        self.sq_tail = tail;
        core::ptr::write_volatile(self.sq_db_addr as *mut u32, tail as u32);
        io_fence();

        let start = crate::clint::mtime();
        let budget = (crate::clint::FREQ / 1000).saturating_mul(timeout_ms.max(100));
        let mut head = self.cq_head;
        let mut phase = self.cq_phase;
        let mut any_err = false;
        let mut seen_mask = 0u64;
        let expected_mask = if count == 64 { u64::MAX } else { (1u64 << count) - 1 };

        for _ in 0..count {
            let cqe_ptr = self.cq_ptr.add(head as usize);
            let status: u16;
            loop {
                dcache_inval_range(cqe_ptr as usize, 16);
                let s = u16::from_le(core::ptr::read_volatile(&(*cqe_ptr).status));
                if (s & 1) == phase {
                    status = s;
                    break;
                }
                if crate::clint::mtime().wrapping_sub(start) > budget {
                    if head != self.cq_head {
                        self.cq_head = head;
                        self.cq_phase = phase;
                        core::ptr::write_volatile(self.cq_db_addr as *mut u32, head as u32);
                        io_fence();
                    }
                    return Err(StorageError::IoError);
                }
                core::hint::spin_loop();
            }

            let cid = u16::from_le(core::ptr::read_volatile(&(*cqe_ptr).command_id));
            let slot = (cid & 0xFF) as usize;
            if (cid & 0xFF00) == epoch_hi && slot < count {
                seen_mask |= 1u64 << slot;
            } else {
                any_err = true;
            }
            if (status >> 1) != 0 {
                any_err = true;
            }

            if head + 1 >= self.q_depth {
                head = 0;
                phase ^= 1;
            } else {
                head += 1;
            }
        }

        // Single CQ doorbell write acknowledging all `count` completions!
        self.cq_head = head;
        self.cq_phase = phase;
        core::ptr::write_volatile(self.cq_db_addr as *mut u32, head as u32);
        io_fence();

        for &dma in &dma_addrs[..count] {
            dcache_inval_range(dma as usize, NVME_PAGE_SIZE);
        }

        if any_err || seen_mask != expected_mask {
            Err(StorageError::IoError)
        } else {
            Ok(())
        }
    }
}

#[inline]
pub fn is_active() -> bool {
    NVME_ACTIVE.load(Ordering::Acquire)
}

#[inline]
fn read_queue_index() -> usize {
    let nq = NVME_NUM_IO_QUEUES.load(Ordering::Relaxed).max(1);
    let slot = match crate::storage::current_hart() {
        6 => 0,     // Ledger-A (Stripe 0: Shards 0..4)
        5 => 1,     // Ledger-B (Stripe 1: Shards 5..10)
        4 | 7 => 2, // Ledger-C (Stripe 2: Shards 11..15)
        _ => 3,     // Harts 0..3 (RPC / Bootstrap / Maintenance)
    };
    slot % nq
}

#[inline]
fn write_queue_index() -> usize {
    let nq = NVME_NUM_IO_QUEUES.load(Ordering::Relaxed).max(1);
    // Dedicated Queue 3 (`QID = 4`) for Hart 7 background WAL + home-page DMA writes so Cluster 1
    // B-Tree leaf reads on Queues 0..2 never block behind multi-megabyte WAL writes.
    3 % nq
}

#[inline]
fn is_valid_uboot_ram_ptr(addr: usize) -> bool {
    (0x1000_0000..HIGH_DRAM_THRESHOLD).contains(&addr) && (addr & 7) == 0
}

/// Resolves `(bar0_mmio_addr, uboot_ndev_addr)` directly from U-Boot's live `struct blk_desc *`
/// cookie without touching any unclocked PCIe controller registers.
fn discover_nvme_from_uboot_cookie(cookie: *mut c_void) -> Option<(usize, usize)> {
    let dd = cookie as usize;
    if !is_valid_uboot_ram_ptr(dd) {
        return None;
    }
    // SAFETY: Every pointer hop is validated to lie within 8-byte-aligned Bank 0 DRAM
    // (`0x1000_0000..0x8000_0000`) and cross-checked via two circular U-Boot DM invariants:
    // `ns_udev->uclass_plat_ == dd` and `ndev->udev == ns_udev->parent`.
    unsafe {
        let ns_udev = core::ptr::read_volatile((dd + UBOOT_BLK_DESC_BDEV_OFF) as *const usize);
        if !is_valid_uboot_ram_ptr(ns_udev) {
            return None;
        }
        let uclass_plat =
            core::ptr::read_volatile((ns_udev + UBOOT_UDEVICE_UCLASS_PLAT_OFF) as *const usize);
        if uclass_plat != dd {
            return None;
        }

        let parent_udev =
            core::ptr::read_volatile((ns_udev + UBOOT_UDEVICE_PARENT_OFF) as *const usize);
        let ns_priv = core::ptr::read_volatile((ns_udev + UBOOT_UDEVICE_PRIV_OFF) as *const usize);
        if !is_valid_uboot_ram_ptr(parent_udev) || !is_valid_uboot_ram_ptr(ns_priv) {
            return None;
        }

        let ndev = core::ptr::read_volatile((ns_priv + UBOOT_NVME_NS_DEV_OFF) as *const usize);
        if !is_valid_uboot_ram_ptr(ndev) {
            return None;
        }
        let ndev_udev =
            core::ptr::read_volatile((ndev + UBOOT_NVME_DEV_UDEV_OFF) as *const usize);
        if ndev_udev != parent_udev {
            return None;
        }

        let bar0 = core::ptr::read_volatile((ndev + UBOOT_NVME_DEV_BAR_OFF) as *const usize);
        if !(0x8000_0000..0xC000_0000).contains(&bar0) || (bar0 & 0xFFF) != 0 {
            return None;
        }

        let vs = crate::trap::probe_read_u32(bar0 + BAR_VS)?;
        let cc = crate::trap::probe_read_u32(bar0 + BAR_CC)?;
        let csts = crate::trap::probe_read_u32(bar0 + BAR_CSTS)?;
        if (0x0001_0000..=0x0003_FFFF).contains(&vs)
            && vs != u32::MAX
            && (cc & NVME_CC_ENABLE) != 0
            && (csts & (NVME_CSTS_RDY | NVME_CSTS_CFS)) == NVME_CSTS_RDY
        {
            Some((bar0, ndev))
        } else {
            None
        }
    }
}

/// If native takeover fails after `CC.EN = 0`, restores U-Boot's original Admin (`queues[0]`)
/// and I/O (`queues[1]`) queues on the NVMe controller and resets U-Boot's ring indices in RAM
/// so U-Boot `API_dev_read` / `API_dev_write` fallback continues to operate cleanly.
unsafe fn restore_uboot_nvme(ndev: usize, bar0: usize, cap_timeout_ms: u64, db_stride_bytes: usize) {
    if !is_valid_uboot_ram_ptr(ndev) {
        return;
    }
    let queues_arr = core::ptr::read_volatile((ndev + UBOOT_NVME_DEV_QUEUES_OFF) as *const usize);
    if !is_valid_uboot_ram_ptr(queues_arr) {
        return;
    }
    let aq = core::ptr::read_volatile(queues_arr as *const usize);
    let ioq = core::ptr::read_volatile((queues_arr + 8) as *const usize);
    if !is_valid_uboot_ram_ptr(aq) || !is_valid_uboot_ram_ptr(ioq) {
        return;
    }
    let aq_sq = core::ptr::read_volatile((aq + UBOOT_NVMEQ_SQ_CMDS_OFF) as *const usize);
    let aq_cq = core::ptr::read_volatile((aq + UBOOT_NVMEQ_CQES_OFF) as *const usize);
    let aq_depth = core::ptr::read_volatile((aq + UBOOT_NVMEQ_Q_DEPTH_OFF) as *const u16);
    let io_sq = core::ptr::read_volatile((ioq + UBOOT_NVMEQ_SQ_CMDS_OFF) as *const usize);
    let io_cq = core::ptr::read_volatile((ioq + UBOOT_NVMEQ_CQES_OFF) as *const usize);
    let io_depth = core::ptr::read_volatile((ioq + UBOOT_NVMEQ_Q_DEPTH_OFF) as *const u16);
    if !is_valid_uboot_ram_ptr(aq_sq)
        || !is_valid_uboot_ram_ptr(aq_cq)
        || !is_valid_uboot_ram_ptr(io_sq)
        || !is_valid_uboot_ram_ptr(io_cq)
        || aq_depth < 2
        || io_depth < 2
    {
        return;
    }

    let mut cc = read_reg32(bar0, BAR_CC);
    cc &= !(NVME_CC_SHN_MASK | NVME_CC_ENABLE);
    write_reg32(bar0, BAR_CC, cc);
    if !wait_csts(bar0, NVME_CSTS_RDY, 0, cap_timeout_ms) {
        return;
    }

    core::ptr::write_bytes(aq_cq as *mut u8, 0, (aq_depth as usize) * 16);
    dcache_flush_range(aq_cq, 64.max((aq_depth as usize) * 16));
    core::ptr::write_bytes(io_cq as *mut u8, 0, (io_depth as usize) * 16);
    dcache_flush_range(io_cq, 64.max((io_depth as usize) * 16));

    core::ptr::write_volatile((aq + UBOOT_NVMEQ_SQ_TAIL_OFF) as *mut u16, 0);
    core::ptr::write_volatile((aq + UBOOT_NVMEQ_CQ_HEAD_OFF) as *mut u16, 0);
    core::ptr::write_volatile((aq + UBOOT_NVMEQ_CQ_PHASE_OFF) as *mut u8, 1);
    core::ptr::write_volatile((ioq + UBOOT_NVMEQ_SQ_TAIL_OFF) as *mut u16, 0);
    core::ptr::write_volatile((ioq + UBOOT_NVMEQ_CQ_HEAD_OFF) as *mut u16, 0);
    core::ptr::write_volatile((ioq + UBOOT_NVMEQ_CQ_PHASE_OFF) as *mut u8, 1);

    let aqa = ((aq_depth as u32) - 1) | (((aq_depth as u32) - 1) << 16);
    write_reg32(bar0, BAR_AQA, aqa);
    write_reg64(bar0, BAR_ASQ, aq_sq as u64);
    write_reg64(bar0, BAR_ACQ, aq_cq as u64);

    let ctrl_cfg = core::ptr::read_volatile((ndev + UBOOT_NVME_DEV_CTRL_CFG_OFF) as *const u32);
    let new_cc = (ctrl_cfg & !NVME_CC_SHN_MASK) | NVME_CC_ENABLE;
    write_reg32(bar0, BAR_CC, new_cc);
    if !wait_csts(bar0, NVME_CSTS_RDY, NVME_CSTS_RDY, cap_timeout_ms) {
        return;
    }

    // Re-create QID=1 CQ and SQ on U-Boot's restored Admin Queue, then sync U-Boot's AQ indices.
    let mut tmp_admin = NvmeQueueState::empty();
    tmp_admin.ready = true;
    tmp_admin.qid = 0;
    tmp_admin.q_depth = aq_depth;
    tmp_admin.cq_phase = 1;
    tmp_admin.cmd_seq = 1;
    tmp_admin.sq_ptr = aq_sq as *mut NvmeSqe;
    tmp_admin.cq_ptr = aq_cq as *const NvmeCqe;
    tmp_admin.sq_db_addr = bar0 + BAR_DBS;
    tmp_admin.cq_db_addr = bar0 + BAR_DBS + db_stride_bytes;

    let mut set_q = NvmeSqe::zeroed();
    set_q.opcode = NVME_ADMIN_SET_FEATURES;
    set_q.cdw10 = NVME_FEAT_NUM_QUEUES.to_le();
    set_q.cdw11 = 0;
    let _ = tmp_admin.submit_sync(set_q, 5000);

    let mut create_cq = NvmeSqe::zeroed();
    create_cq.opcode = NVME_ADMIN_CREATE_CQ;
    create_cq.prp1 = (io_cq as u64).to_le();
    create_cq.cdw10 = (1u32 | (((io_depth as u32) - 1) << 16)).to_le();
    create_cq.cdw11 = ((NVME_QUEUE_PHYS_CONTIG | NVME_CQ_IRQ_ENABLED) as u32).to_le();
    let _ = tmp_admin.submit_sync(create_cq, 5000);

    let mut create_sq = NvmeSqe::zeroed();
    create_sq.opcode = NVME_ADMIN_CREATE_SQ;
    create_sq.prp1 = (io_sq as u64).to_le();
    create_sq.cdw10 = (1u32 | (((io_depth as u32) - 1) << 16)).to_le();
    create_sq.cdw11 = (((NVME_QUEUE_PHYS_CONTIG | NVME_SQ_PRIO_MEDIUM) as u32) | (1u32 << 16)).to_le();
    let _ = tmp_admin.submit_sync(create_sq, 5000);

    core::ptr::write_volatile((aq + UBOOT_NVMEQ_SQ_TAIL_OFF) as *mut u16, tmp_admin.sq_tail);
    core::ptr::write_volatile((aq + UBOOT_NVMEQ_CQ_HEAD_OFF) as *mut u16, tmp_admin.cq_head);
    core::ptr::write_volatile((aq + UBOOT_NVMEQ_CQ_PHASE_OFF) as *mut u8, tmp_admin.cq_phase as u8);
    dcache_flush_range(aq, 64);
    dcache_flush_range(ioq, 64);
}

/// Discovers the live Ky X1 PCIe NVMe controller via `uboot_cookie`, configures up to 4 `QD=64`
/// hardware I/O queues, and validates Bank 0 + High-DRAM Bank 1 `QD=8` scatter readback byte-for-byte
/// against `ref_header_4k` (read at `ref_lba_512` via U-Boot prior to takeover).
pub fn try_init(
    uboot_cookie: *mut c_void,
    expected_sectors_512: u64,
    ref_lba_512: u64,
    ref_header_4k: &[u8; 4096],
    can_test_high_dram: bool,
) -> bool {
    if !cfg!(target_arch = "riscv64") {
        return false;
    }
    let Some((bar0, uboot_ndev)) = discover_nvme_from_uboot_cookie(uboot_cookie) else {
        tracing::warn!(
            "[nvme] Could not resolve NVMe BAR0 from U-Boot cookie {:#x}; keeping U-Boot block driver",
            uboot_cookie as usize
        );
        return false;
    };

    // SAFETY: `bar0` was resolved directly from U-Boot's active `ndev->bar` and verified readable,
    // and single-threaded boot `init_shards` runs before any worker harts touch storage.
    unsafe {
        let cap = read_reg64(bar0, BAR_CAP);
        let mps_min = ((cap >> 48) & 0xF) as usize;
        if mps_min != 0 {
            tracing::warn!("[nvme] Unsupported controller MPSMIN={} (expected 4KB)", mps_min);
            return false;
        }
        let mqes_plus_1 = (((cap & 0xFFFF) as usize) + 1).clamp(2, IO_Q_MAX_DEPTH);
        let db_stride_bytes = 4usize << (((cap >> 32) & 0xF) as usize);
        let cap_timeout_ms = (((cap >> 24) & 0xFF).max(4)) * 500;

        tracing::info!(
            "[nvme] Resolved NVMe BAR0={:#x} (MQES={}, stride={}B, timeout={}ms)",
            bar0,
            mqes_plus_1,
            db_stride_bytes,
            cap_timeout_ms
        );

        // 1. Controller Level Reset (`CC.EN = 0 -> CSTS.RDY == 0`), preserving PCIe link & BAR0.
        let mut cc = read_reg32(bar0, BAR_CC);
        cc &= !(NVME_CC_SHN_MASK | NVME_CC_ENABLE);
        write_reg32(bar0, BAR_CC, cc);
        if !wait_csts(bar0, NVME_CSTS_RDY, 0, cap_timeout_ms) {
            tracing::error!("[nvme] Controller disable timeout (CSTS.RDY did not clear)");
            restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
            return false;
        }

        // 2. Configure 16-entry Admin SQ/CQ in 4KB-aligned `.bss` Bank 0 DRAM and re-enable controller
        // (matching U-Boot `nvme_configure_admin_queue` without touching `BAR_INTMS`).
        let mut admin = ADMIN_QUEUE.lock();
        admin.init_ring(
            0,
            ADMIN_Q_DEPTH as u16,
            (&raw mut ADMIN_SQ_PAGE.entries) as *mut NvmeSqe,
            (&raw mut ADMIN_CQ_PAGE.entries) as *mut NvmeCqe,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            bar0,
            db_stride_bytes,
        );

        let aqa = ((ADMIN_Q_DEPTH as u32) - 1) | (((ADMIN_Q_DEPTH as u32) - 1) << 16);
        write_reg32(bar0, BAR_AQA, aqa);
        write_reg64(bar0, BAR_ASQ, admin.sq_ptr as u64);
        write_reg64(bar0, BAR_ACQ, admin.cq_ptr as u64);

        let new_cc = NVME_CC_ENABLE
            | NVME_CC_CSS_NVM
            | NVME_CC_ARB_RR
            | NVME_CC_SHN_NONE
            | NVME_CC_IOSQES
            | NVME_CC_IOCQES;
        write_reg32(bar0, BAR_CC, new_cc);
        if !wait_csts(bar0, NVME_CSTS_RDY, NVME_CSTS_RDY, cap_timeout_ms) {
            tracing::error!("[nvme] Controller enable timeout (CSTS.RDY did not set)");
            drop(admin);
            restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
            return false;
        }

        // 3. Request up to `MAX_IO_QUEUES` (`4`) I/O SQ/CQ pairs via `Set Features (NUM_QUEUES)`.
        let req_q = ((MAX_IO_QUEUES - 1) as u32) | (((MAX_IO_QUEUES - 1) as u32) << 16);
        let mut set_q = NvmeSqe::zeroed();
        set_q.opcode = NVME_ADMIN_SET_FEATURES;
        set_q.cdw10 = NVME_FEAT_NUM_QUEUES.to_le();
        set_q.cdw11 = req_q.to_le();
        let num_queues = match admin.submit_sync(set_q, 5000) {
            Ok(res) => {
                let nsq = (res & 0xFFFF) as usize + 1;
                let ncq = ((res >> 16) & 0xFFFF) as usize + 1;
                nsq.min(ncq).clamp(1, MAX_IO_QUEUES)
            }
            Err(_) => 1,
        };

        // 4. Create `num_queues` I/O Completion & Submission Queues (`QID = 1..=num_queues`, `QD = mqes_plus_1`).
        for q_idx in 0..num_queues {
            let qid = (q_idx + 1) as u16;
            let mut ioq = IO_QUEUES[q_idx].0.lock();
            ioq.init_ring(
                qid,
                mqes_plus_1 as u16,
                (&raw mut IO_SQ_PAGES[q_idx].entries) as *mut NvmeSqe,
                (&raw mut IO_CQ_PAGES[q_idx].entries) as *mut NvmeCqe,
                (&raw mut IO_PRP_PAGES[q_idx].prps) as *mut u64,
                (&raw mut IO_BOUNCE_PAGES[q_idx][0]) as *mut AlignedPage4K,
                bar0,
                db_stride_bytes,
            );

            // Match U-Boot `nvme_alloc_cq` (`NVME_QUEUE_PHYS_CONTIG | NVME_CQ_IRQ_ENABLED`, `irq_vector = qid - 1`).
            let cq_flags_irq = (NVME_QUEUE_PHYS_CONTIG | NVME_CQ_IRQ_ENABLED) as u32;
            let irq_vec = ((qid - 1) as u32) << 16;
            let mut create_cq = NvmeSqe::zeroed();
            create_cq.opcode = NVME_ADMIN_CREATE_CQ;
            create_cq.prp1 = (ioq.cq_ptr as u64).to_le();
            create_cq.cdw10 = ((qid as u32) | (((mqes_plus_1 as u32) - 1) << 16)).to_le();
            create_cq.cdw11 = (cq_flags_irq | irq_vec).to_le();
            if admin.submit_sync(create_cq, 5000).is_err() {
                create_cq.cdw11 = (NVME_QUEUE_PHYS_CONTIG as u32).to_le();
                if admin.submit_sync(create_cq, 5000).is_err() {
                    tracing::error!("[nvme] Create I/O CQ {} failed", qid);
                    drop(ioq);
                    drop(admin);
                    restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
                    return false;
                }
            }

            let mut create_sq = NvmeSqe::zeroed();
            create_sq.opcode = NVME_ADMIN_CREATE_SQ;
            create_sq.prp1 = (ioq.sq_ptr as u64).to_le();
            create_sq.cdw10 = ((qid as u32) | (((mqes_plus_1 as u32) - 1) << 16)).to_le();
            let sq_flags = (NVME_QUEUE_PHYS_CONTIG | NVME_SQ_PRIO_MEDIUM) as u32;
            create_sq.cdw11 = (sq_flags | ((qid as u32) << 16)).to_le();
            if admin.submit_sync(create_sq, 5000).is_err() {
                tracing::error!("[nvme] Create I/O SQ {} failed", qid);
                drop(ioq);
                drop(admin);
                restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
                return false;
            }
        }

        // 5. Identify Controller (`CNS = 1`) using 4KB-aligned `.bss` `ADMIN_SCRATCH`.
        let scratch_ptr = (&raw mut ADMIN_SCRATCH.bytes) as *mut u8;
        core::ptr::write_bytes(scratch_ptr, 0, NVME_PAGE_SIZE);
        dcache_flush_range(scratch_ptr as usize, NVME_PAGE_SIZE);

        let mut id_ctrl = NvmeSqe::zeroed();
        id_ctrl.opcode = NVME_ADMIN_IDENTIFY;
        id_ctrl.prp1 = (scratch_ptr as u64).to_le();
        id_ctrl.cdw10 = 1u32.to_le();
        if admin.submit_sync(id_ctrl, 5000).is_err() {
            tracing::error!("[nvme] Identify Controller failed");
            drop(admin);
            restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
            return false;
        }
        dcache_inval_range(scratch_ptr as usize, NVME_PAGE_SIZE);

        let scratch_slice = core::slice::from_raw_parts(scratch_ptr, NVME_PAGE_SIZE);
        let mdts = scratch_slice[77];
        let nn = u32::from_le_bytes(scratch_slice[516..520].try_into().unwrap()).max(1);
        let vwc = (scratch_slice[525] & 1) != 0;
        let max_xfer_bytes = if mdts == 0 {
            128 * 1024
        } else {
            (NVME_PAGE_SIZE.checked_shl(mdts as u32).unwrap_or(128 * 1024)).clamp(4096, 128 * 1024)
        };

        // 6. Identify Namespace (`CNS = 0`) matching `expected_sectors_512`.
        let mut found_ns: Option<(u32, usize)> = None;
        for nsid in 1..=nn.min(16) {
            core::ptr::write_bytes(scratch_ptr, 0, NVME_PAGE_SIZE);
            dcache_flush_range(scratch_ptr as usize, NVME_PAGE_SIZE);

            let mut id_ns = NvmeSqe::zeroed();
            id_ns.opcode = NVME_ADMIN_IDENTIFY;
            id_ns.nsid = nsid.to_le();
            id_ns.prp1 = (scratch_ptr as u64).to_le();
            id_ns.cdw10 = 0u32.to_le();
            if admin.submit_sync(id_ns, 5000).is_err() {
                continue;
            }
            dcache_inval_range(scratch_ptr as usize, NVME_PAGE_SIZE);

            let ns_bytes = core::slice::from_raw_parts(scratch_ptr, NVME_PAGE_SIZE);
            let nsze = u64::from_le_bytes(ns_bytes[0..8].try_into().unwrap());
            if nsze == 0 {
                continue;
            }
            let flbas = (ns_bytes[26] & 0x0F) as usize;
            let lbaf_off = 128 + flbas * 4;
            let ds = ns_bytes[lbaf_off + 2] as usize;
            if !(9..=12).contains(&ds) {
                continue;
            }
            let sectors_512 = nsze << (ds - 9);
            if sectors_512 == expected_sectors_512 || found_ns.is_none() {
                found_ns = Some((nsid, ds));
                if sectors_512 == expected_sectors_512 {
                    break;
                }
            }
        }
        drop(admin);

        let Some((nsid, lba_shift)) = found_ns else {
            tracing::error!("[nvme] No valid NVMe namespace found");
            restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
            return false;
        };

        NVME_NSID.store(nsid as usize, Ordering::Relaxed);
        NVME_LBA_SHIFT.store(lba_shift, Ordering::Relaxed);
        NVME_MAX_XFER_BYTES.store(max_xfer_bytes, Ordering::Relaxed);
        NVME_NUM_IO_QUEUES.store(num_queues, Ordering::Relaxed);
        NVME_VWC.store(vwc, Ordering::Relaxed);

        // 7. Self-Test #1: Bank 0 4KB-aligned single-page readback parity against U-Boot `ref_header_4k`.
        core::ptr::write_bytes(scratch_ptr, 0, NVME_PAGE_SIZE);
        dcache_flush_range(scratch_ptr as usize, NVME_PAGE_SIZE);
        {
            let mut q0 = IO_QUEUES[0].0.lock();
            let lbas = [ref_lba_512];
            let dmas = [scratch_ptr as u64];
            if q0
                .submit_read_4k_batch(nsid, lba_shift, &lbas, &dmas, 5000)
                .is_err()
                || core::slice::from_raw_parts(scratch_ptr, NVME_PAGE_SIZE) != &ref_header_4k[..]
            {
                tracing::error!("[nvme] Self-Test #1 (Bank 0 4KB read parity) FAILED");
                drop(q0);
                restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
                return false;
            }
        }

        NVME_ACTIVE.store(true, Ordering::Release);

        // 8. Self-Test #2: Multi-command (`QD=8`) scatter readback into High DRAM Bank 1 (`0x1_0000_0000`)
        // (or stack `AlignedBlock`s if Bank 1 is disabled), exercising the exact production scatter path.
        if can_test_high_dram {
            let bank1_base = crate::storage::bpm::HIGH_DRAM_BASE as *mut [u8; 4096];
            let mut reqs: [(u64, *mut [u8; 4096]); 8] = [(0, core::ptr::null_mut()); 8];
            for i in 0..8 {
                let p = bank1_base.add(i);
                core::ptr::write_bytes(p as *mut u8, 0xA5, NVME_PAGE_SIZE);
                reqs[i] = (ref_lba_512, p);
            }
            let scatter_ok = read_4k_scatter(&reqs).is_ok()
                && (0..8).all(|i| &*bank1_base.add(i) == ref_header_4k);
            for i in 0..8 {
                core::ptr::write_bytes(bank1_base.add(i) as *mut u8, 0, NVME_PAGE_SIZE);
            }
            if !scatter_ok {
                NVME_ACTIVE.store(false, Ordering::Release);
                tracing::error!("[nvme] Self-Test #2 (QD=8 High DRAM scatter parity) FAILED");
                restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
                return false;
            }
        } else {
            let mut stack_bufs = [AlignedBlock::new(); 4];
            let mut reqs: [(u64, *mut [u8; 4096]); 4] = [(0, core::ptr::null_mut()); 4];
            for i in 0..4 {
                reqs[i] = (ref_lba_512, &raw mut stack_bufs[i].bytes);
            }
            if read_4k_scatter(&reqs).is_err()
                || stack_bufs.iter().any(|b| &b.bytes != ref_header_4k)
            {
                NVME_ACTIVE.store(false, Ordering::Release);
                tracing::error!("[nvme] Self-Test #2 (QD=4 scatter parity) FAILED");
                restore_uboot_nvme(uboot_ndev, bar0, cap_timeout_ms, db_stride_bytes);
                return false;
            }
        }

        tracing::info!(
            "[nvme] Native Multi-Queue PCIe NVMe active! BAR0={:#x}, Queues={}, QD={}, LBA={}B, VWC={}",
            bar0,
            num_queues,
            mqes_plus_1,
            1usize << lba_shift,
            vwc
        );
        true
    }
}

/// Executes `requests.len()` non-contiguous 4 KB NVMe reads in `QD <= 63` doorbell bursts on the
/// caller hart's dedicated hardware I/O queue (`Harts 6, 5, 4/7` run lock-free in parallel).
///
/// # Safety
/// Every `*mut [u8; 4096]` in `requests` must point to a valid, exclusively owned 4 KB buffer.
pub unsafe fn read_4k_scatter(requests: &[(u64, *mut [u8; 4096])]) -> Result<(), StorageError> {
    if requests.is_empty() {
        return Ok(());
    }
    if !is_active() {
        return Err(StorageError::IoError);
    }

    let q_idx = read_queue_index();
    let nsid = NVME_NSID.load(Ordering::Relaxed) as u32;
    let lba_shift = NVME_LBA_SHIFT.load(Ordering::Relaxed);

    let t0 = crate::clint::mtime();
    let mut q = IO_QUEUES[q_idx].0.lock();
    let t1 = crate::clint::mtime();

    let max_batch = ((q.q_depth as usize).saturating_sub(1)).min(MAX_SCATTER_BATCH);
    let mut lbas = [0u64; MAX_SCATTER_BATCH];
    let mut dmas = [0u64; MAX_SCATTER_BATCH];

    let mut offset = 0usize;
    while offset < requests.len() {
        let count = (requests.len() - offset).min(max_batch);
        let mut bounced_mask = 0u64;
        for i in 0..count {
            let (lba_512, dst_ptr) = requests[offset + i];
            lbas[i] = lba_512;
            let addr = dst_ptr as usize;
            // Zero-copy PRP1 when `dst` is 4KB-aligned in Bank 0 DRAM (`< 0x8000_0000`);
            // High DRAM Bank 1 (`>= 0x1_0000_0000`) and non-page-aligned buffers DMA into the
            // queue's dedicated 4KB-aligned `.bss` Bank 0 `IO_BOUNCE_PAGES` window at full `QD=63`.
            if (addr & (NVME_PAGE_SIZE - 1)) == 0 && addr < HIGH_DRAM_THRESHOLD {
                dmas[i] = addr as u64;
            } else {
                dmas[i] = (&raw mut (*q.bounce_ptr.add(i)).bytes) as u64;
                bounced_mask |= 1u64 << i;
            }
        }

        q.submit_read_4k_batch(nsid, lba_shift, &lbas[..count], &dmas[..count], 5000)?;

        if bounced_mask != 0 {
            for i in 0..count {
                if (bounced_mask & (1u64 << i)) != 0 {
                    let dst_ptr = requests[offset + i].1;
                    (*dst_ptr).copy_from_slice(&(*q.bounce_ptr.add(i)).bytes);
                }
            }
        }
        offset += count;
    }

    let t2 = crate::clint::mtime();
    drop(q);

    let total_reads = requests.len() as u64;
    crate::uboot::DEV_IO_PROF[0].fetch_add(total_reads, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[1].fetch_add(total_reads * 8, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[2].fetch_add(t1.wrapping_sub(t0), Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[3].fetch_add(t2.wrapping_sub(t1), Ordering::Relaxed);
    Ok(())
}

/// Reads `sectors_512` contiguous 512-byte sectors (`sectors_512 % 8 == 0`) starting at
/// `start_lba_512` into `dst` using the caller hart's NVMe read queue.
///
/// # Safety
/// `dst` must be valid for writes of `(sectors_512 * 512)` bytes.
pub unsafe fn read_sectors(
    start_lba_512: u64,
    sectors_512: u64,
    dst: *mut u8,
) -> Result<(), StorageError> {
    if sectors_512 == 0 {
        return Ok(());
    }
    if !is_active() || (sectors_512 & 7) != 0 {
        return Err(StorageError::IoError);
    }
    let pages = (sectors_512 / 8) as usize;
    if pages == 1 {
        let req = [(start_lba_512, dst as *mut [u8; 4096])];
        return read_4k_scatter(&req);
    }

    let q_idx = read_queue_index();
    let nsid = NVME_NSID.load(Ordering::Relaxed) as u32;
    let lba_shift = NVME_LBA_SHIFT.load(Ordering::Relaxed);
    let shift_from_512 = lba_shift.saturating_sub(9);
    let max_xfer_pages = (NVME_MAX_XFER_BYTES.load(Ordering::Relaxed) / NVME_PAGE_SIZE).clamp(1, 32);

    let t0 = crate::clint::mtime();
    let mut q = IO_QUEUES[q_idx].0.lock();
    let t1 = crate::clint::mtime();

    let mut done_pages = 0usize;
    while done_pages < pages {
        let chunk_pages = (pages - done_pages).min(max_xfer_pages);
        let chunk_bytes = chunk_pages * NVME_PAGE_SIZE;
        let cur_dst = dst.add(done_pages * NVME_PAGE_SIZE);
        let cur_addr = cur_dst as usize;
        let use_bounce =
            (cur_addr & (NVME_PAGE_SIZE - 1)) != 0 || cur_addr >= HIGH_DRAM_THRESHOLD;

        let dma_addr = if use_bounce {
            q.bounce_ptr as usize
        } else {
            cur_addr
        };
        dcache_flush_range(dma_addr, chunk_bytes);

        let (prp1, prp2) = q.setup_prps(dma_addr as u64, chunk_bytes)?;
        let slba = (start_lba_512 + (done_pages as u64) * 8) >> shift_from_512;
        let nlb_minus_1 = (((chunk_pages * 8) >> shift_from_512).saturating_sub(1)) as u32;

        let mut cmd = NvmeSqe::zeroed();
        cmd.opcode = NVME_CMD_READ;
        cmd.nsid = nsid.to_le();
        cmd.prp1 = prp1.to_le();
        cmd.prp2 = prp2.to_le();
        cmd.cdw10 = (slba as u32).to_le();
        cmd.cdw11 = ((slba >> 32) as u32).to_le();
        cmd.cdw12 = nlb_minus_1.to_le();

        q.submit_sync(cmd, 5000)?;
        dcache_inval_range(dma_addr, chunk_bytes);

        if use_bounce {
            core::ptr::copy_nonoverlapping(q.bounce_ptr as *const u8, cur_dst, chunk_bytes);
        }
        done_pages += chunk_pages;
    }

    let t2 = crate::clint::mtime();
    drop(q);

    crate::uboot::DEV_IO_PROF[0].fetch_add(1, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[1].fetch_add(sectors_512, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[2].fetch_add(t1.wrapping_sub(t0), Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[3].fetch_add(t2.wrapping_sub(t1), Ordering::Relaxed);
    Ok(())
}

/// Writes `sectors_512` contiguous 512-byte sectors (`sectors_512 % 8 == 0`) starting at
/// `start_lba_512` from `src` using the dedicated NVMe write queue (`Queue 3`), keeping read
/// queues `0..2` completely unblocked during WAL / Bloom flushes.
///
/// # Safety
/// `src` must be valid for reads of `(sectors_512 * 512)` bytes.
pub unsafe fn write_sectors(
    start_lba_512: u64,
    sectors_512: u64,
    src: *const u8,
) -> Result<(), StorageError> {
    if sectors_512 == 0 {
        return Ok(());
    }
    if !is_active() || (sectors_512 & 7) != 0 {
        return Err(StorageError::IoError);
    }

    let pages = (sectors_512 / 8) as usize;
    let q_idx = write_queue_index();
    let nsid = NVME_NSID.load(Ordering::Relaxed) as u32;
    let lba_shift = NVME_LBA_SHIFT.load(Ordering::Relaxed);
    let shift_from_512 = lba_shift.saturating_sub(9);
    let max_xfer_pages = (NVME_MAX_XFER_BYTES.load(Ordering::Relaxed) / NVME_PAGE_SIZE).clamp(1, 32);

    let t0 = crate::clint::mtime();
    let mut q = IO_QUEUES[q_idx].0.lock();
    let t1 = crate::clint::mtime();

    let mut done_pages = 0usize;
    while done_pages < pages {
        let chunk_pages = (pages - done_pages).min(max_xfer_pages);
        let chunk_bytes = chunk_pages * NVME_PAGE_SIZE;
        let cur_src = src.add(done_pages * NVME_PAGE_SIZE);
        let cur_addr = cur_src as usize;
        let use_bounce =
            (cur_addr & (NVME_PAGE_SIZE - 1)) != 0 || cur_addr >= HIGH_DRAM_THRESHOLD;

        let dma_addr = if use_bounce {
            let b_ptr = q.bounce_ptr as *mut u8;
            core::ptr::copy_nonoverlapping(cur_src, b_ptr, chunk_bytes);
            b_ptr as usize
        } else {
            cur_addr
        };
        dcache_flush_range(dma_addr, chunk_bytes);

        let (prp1, prp2) = q.setup_prps(dma_addr as u64, chunk_bytes)?;
        let slba = (start_lba_512 + (done_pages as u64) * 8) >> shift_from_512;
        let nlb_minus_1 = (((chunk_pages * 8) >> shift_from_512).saturating_sub(1)) as u32;

        let mut cmd = NvmeSqe::zeroed();
        cmd.opcode = NVME_CMD_WRITE;
        cmd.nsid = nsid.to_le();
        cmd.prp1 = prp1.to_le();
        cmd.prp2 = prp2.to_le();
        cmd.cdw10 = (slba as u32).to_le();
        cmd.cdw11 = ((slba >> 32) as u32).to_le();
        cmd.cdw12 = nlb_minus_1.to_le();

        q.submit_sync(cmd, 10_000)?;
        done_pages += chunk_pages;
    }

    let t2 = crate::clint::mtime();
    drop(q);

    crate::uboot::DEV_IO_PROF[4].fetch_add(1, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[5].fetch_add(sectors_512, Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[6].fetch_add(t1.wrapping_sub(t0), Ordering::Relaxed);
    crate::uboot::DEV_IO_PROF[7].fetch_add(t2.wrapping_sub(t1), Ordering::Relaxed);
    Ok(())
}

/// Flushes the NVMe controller's Volatile Write Cache (`NVME_CMD_FLUSH`) if `VWC` is present,
/// ensuring WAL commit durability across sudden power loss.
pub fn flush_volatile_write_cache() -> Result<(), StorageError> {
    if !is_active() || !NVME_VWC.load(Ordering::Relaxed) {
        return Ok(());
    }
    let q_idx = write_queue_index();
    let nsid = NVME_NSID.load(Ordering::Relaxed) as u32;
    let mut cmd = NvmeSqe::zeroed();
    cmd.opcode = NVME_CMD_FLUSH;
    cmd.nsid = nsid.to_le();
    let mut q = IO_QUEUES[q_idx].0.lock();
    // SAFETY: `q` is initialized (`is_active() == true`) and exclusively locked.
    unsafe { q.submit_sync(cmd, 10_000).map(|_| ()) }
}
