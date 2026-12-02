//! SoC-specific hardware constants for SpacemiT K3 Pico-ITX (16 GB LPDDR5, 8× X100 + 8× A100).

/// Human-readable SoC identifier logged at boot.
pub const SOC_NAME: &str = "SpacemiT K3 Pico-ITX (16 GB LPDDR5, 8x X100 + 8x A100)";

/// Maximum hardware hart count supported by per-hart arrays and SMP dispatch
/// (Cluster 0..1: 8× X100 @ 2.4 GHz VLEN=256; Cluster 2..3: 8× A100 @ 2.0 GHz VLEN=1024).
pub const MAX_HARTS: usize = 16;

/// Base physical address of the 3.00 GB global allocator heap (`0x1_1C00_0000 .. 0x1_DC00_0000`).
pub const HEAP_START: usize = 0x1_1C00_0000;

/// End physical address of the 3.00 GB global allocator heap (`0x1_DC00_0000`).
pub const HEAP_END: usize = 0x1_DC00_0000;

/// Base physical address of the 64-Shard B-Tree Buffer Pool in K3 LPDDR5 DRAM (`0x1_E000_0000 .. 0x4_D000_0000`).
/// Dual-channel LPDDR5 (`ddrc0` @ `0xcb000000` + `ddrc1` @ `0xcc000000`, `2 × MT62F2G32D4DS` = 16 GiB)
/// spans `0x1_0000_0000 .. 0x5_0000_0000`. Ending at `0x4_D000_0000` leaves the top 768 MiB
/// (`0x4_D000_0000 .. 0x5_0000_0000`) untouched below U-Boot's relocated monitor (`~0x4_FECA_xxxx`),
/// malloc arena, DMA rings, and SimpleFB framebuffer.
pub const HIGH_DRAM_BASE: usize = 0x1_E000_0000;

/// Target resident 4 KB frames per shard in K3 LPDDR5 DRAM:
/// `45,056 * 4 KB = 176 MB/shard` = `11,264 MB (11.00 GB)` across 64 shards,
/// reserving `3,072` overflow frames (`12 MB/shard` = `768 MB` total) up to `HIGH_DRAM_MAX_FRAMES`
/// so asynchronous WAL checkpoints and `2,000`-block bursts never exhaust per-shard clean headroom.
pub const HIGH_DRAM_TARGET_FRAMES: usize = 45_056;

/// Maximum 4 KB frames per shard in K3 LPDDR5 DRAM:
/// `48,128 * 4 KB = 188 MB/shard` = `12,032 MB (11.75 GB)` across 64 shards (`.. 0x4_D000_0000`).
pub const HIGH_DRAM_MAX_FRAMES: usize = 48_128;

/// CLINT `rdtime` counter frequency in Hz on SpacemiT K3 (`24 MHz` `vctcxo_24m`).
pub const CLINT_FREQ: u64 = 24_000_000;

/// SpacemiT K3 Debug UART0 MMIO base address (`serial@d4017000`).
pub const UART0_BASE: usize = 0xD401_7000;

/// SpacemiT K3 SoC Watchdog MMIO base address (`watchdog@d4014000`, APB clock-gated at boot).
pub const WDT_BASE: usize = 0xD401_4000;

/// SpacemiT K3 PWR I2C8 MMIO base address (`i2c@d401d800`, connected to SpacemiT P1 PMIC at `0x41`).
pub const I2C8_BASE: usize = 0xD401_D800;

/// SpacemiT K3 I2C4 MMIO base address (`i2c@d4012800`, HDMI DDC/EDID bus).
pub const I2C4_BASE: usize = 0xD401_2800;
