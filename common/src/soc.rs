//! Platform hardware constants for Generic RISC-V 64-bit (`qemu-system-riscv64 -machine virt`).
//!
//! Preserves the 8-hart / 16-shard bare-metal architecture:
//! - Base RAM (`0x8000_0000 .. 0x1_0000_0000`, 2 GB): OpenSBI, kernel, 256 MB stacks (32 MB/hart),
//!   and 1.45 GB BuddySlabAllocator heap.
//! - High DRAM (`0x1_0000_0000 .. 0x2_8000_0000`, 6 GB when launched with `-m 8G`): automatically
//!   probed at boot for the 5.00 GB 16-shard Buffer Pool Cache (falls back to 640 MB heap cache
//!   when launched with `-m 2G` or `-m 4G`).

/// Human-readable platform identifier logged at boot.
pub const SOC_NAME: &str = "Generic RISC-V 64-bit (QEMU virt, 8 harts)";

/// Maximum hardware hart count (8 harts).
pub const MAX_HARTS: usize = 8;

/// Base physical address of High DRAM above the 4 GB boundary (`0x1_0000_0000 .. 0x2_8000_0000`).
pub const HIGH_DRAM_BASE: usize = 0x1_0000_0000;

/// Target resident 4 KB frames per shard in High DRAM:
/// `81,920 * 4 KB = 320 MB/shard` = `5,120 MB (5.00 GB)` across 16 shards.
pub const HIGH_DRAM_TARGET_FRAMES: usize = 81_920;

/// Maximum 4 KB frames per shard in High DRAM:
/// `86,016 * 4 KB = 336 MB/shard` = `5,376 MB (5.25 GB)` across 16 shards.
pub const HIGH_DRAM_MAX_FRAMES: usize = 86_016;

/// CLINT `rdtime` counter frequency in Hz on QEMU `virt` (10 MHz standard timebase).
pub const CLINT_FREQ: u64 = 10_000_000;

/// NS16550A UART0 MMIO base address on QEMU `virt`.
pub const UART0_BASE: usize = 0x1000_0000;

/// Line Status Register (LSR) byte offset for NS16550A (1-byte register stride).
pub const UART_LSR_OFFSET: usize = 5;

/// First VirtIO MMIO transport slot base address on QEMU `virt`.
pub const VIRTIO_MMIO_BASE: usize = 0x1000_1000;

/// Stride between consecutive VirtIO MMIO slots on QEMU `virt`.
pub const VIRTIO_MMIO_STRIDE: usize = 0x1000;

/// Number of VirtIO MMIO slots on QEMU `virt` (`0x1000_1000 .. 0x1000_8000`).
pub const VIRTIO_MMIO_COUNT: usize = 8;
