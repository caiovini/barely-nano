#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::arch::global_asm;
use core::future::Future;
use core::panic::PanicInfo;
use core::pin::Pin;
use core::str::FromStr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use kernel_common::{buddy_alloc::BuddySlabAllocator, trap, uart};
use rsnano_core::utils::Tickable;
use rsnano_node::Node;
use rsnano_rpc_handler::RpcCommandHandler;
use rsnano_rpc_server::bare_metal::BareMetalRpcServer;

struct InterruptSafeAllocator(BuddySlabAllocator);

impl InterruptSafeAllocator {
    /// Approximate bytes of freed memory currently parked in the slab free lists.
    /// Uses `try_lock` so telemetry and OOM reporting never block on slab locks.
    fn slab_cached_bytes() -> usize {
        ALLOCATOR.0.slab_cached_bytes()
    }

    fn try_slab_cached_bytes() -> Option<usize> {
        Some(ALLOCATOR.0.slab_cached_bytes())
    }

    /// Prints allocator state after a final allocation failure (slabs already drained), so the
    /// post-mortem in orpi.log shows whether the heap is exhausted or just fragmented.
    /// Uses only the UART (no allocation) and `try_lock`, so it cannot deadlock or recurse.
    fn report_oom(&self, layout: core::alloc::Layout) {
        let hart_id: usize;
        // SAFETY: reads the `tp` register, which holds the hart id on this platform.
        unsafe { core::arch::asm!("mv {0}, tp", out(reg) hart_id) };
        let (used, free, size) = self.0.try_stats().unwrap_or((0, 0, 0));
        let _g = kernel_common::uart::UART_LOCK.try_lock();
        kernel_common::uart::print_no_lock(b"[OOM] hart=");
        kernel_common::uart::print_usize_no_lock(hart_id);
        kernel_common::uart::print_no_lock(b" req=");
        kernel_common::uart::print_usize_no_lock(layout.size());
        kernel_common::uart::print_no_lock(b" align=");
        kernel_common::uart::print_usize_no_lock(layout.align());
        kernel_common::uart::print_no_lock(b" heap_size_mb=");
        kernel_common::uart::print_usize_no_lock(size / 1024 / 1024);
        kernel_common::uart::print_no_lock(b" used_mb=");
        kernel_common::uart::print_usize_no_lock(used / 1024 / 1024);
        kernel_common::uart::print_no_lock(b" free_mb=");
        kernel_common::uart::print_usize_no_lock(free / 1024 / 1024);
        kernel_common::uart::print_no_lock(b" slab_cached_mb=");
        kernel_common::uart::print_usize_no_lock(Self::slab_cached_bytes() / 1024 / 1024);
        kernel_common::uart::print_no_lock(b"\n");
    }

    unsafe fn alloc_raw(&self, layout: core::alloc::Layout) -> *mut u8 {
        let _intr = kernel_common::uart::InterruptGuard::new();
        let p = self.0.alloc(layout);
        if !p.is_null() {
            return p;
        }
        self.0.drain_empty_slabs();
        let p = self.0.alloc(layout);
        if p.is_null() {
            self.report_oom(layout);
        }
        p
    }

    unsafe fn dealloc_raw(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        let _intr = kernel_common::uart::InterruptGuard::new();
        self.0.dealloc(ptr, layout);
    }
}

// SAFETY: forwards every call unchanged to `alloc_raw`/`dealloc_raw`.
unsafe impl core::alloc::GlobalAlloc for InterruptSafeAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        self.alloc_raw(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        self.dealloc_raw(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: InterruptSafeAllocator = InterruptSafeAllocator(BuddySlabAllocator::empty());

global_asm!(include_str!("entry.S"));

static BOOT_HART_ID: AtomicUsize = AtomicUsize::new(999);
static BOOT_COMPLETE: AtomicBool = AtomicBool::new(false);
static TRAP_INIT_COMPLETE: AtomicBool = AtomicBool::new(false);
static NODE_INIT_COMPLETE: AtomicBool = AtomicBool::new(false);
/// Set by Hart 1 AFTER it has acquired node_arc+exec and released NODE/EXECUTOR locks.
/// Secondary harts wait for this before grabbing globals to avoid lock contention.
static HART_DISPATCH_READY: AtomicBool = AtomicBool::new(false);
pub static DB_PAGES_FREE: AtomicUsize = AtomicUsize::new(1024);
static MON_DB_KB: AtomicUsize = AtomicUsize::new(0);
static MON_CACHE_MB: AtomicUsize = AtomicUsize::new(0);
static MON_PEERS_TOTAL: AtomicUsize = AtomicUsize::new(0);
static MON_PEERS_OUT: AtomicUsize = AtomicUsize::new(0);
static MON_STAKE_NANO: AtomicUsize = AtomicUsize::new(0);
static MON_BPS: AtomicUsize = AtomicUsize::new(0);
static MON_CPS: AtomicUsize = AtomicUsize::new(0);
static MON_HEAP_USED_MB: AtomicUsize = AtomicUsize::new(0);
static MON_HEAP_FREE_MB: AtomicUsize = AtomicUsize::new(0);
static MON_SLAB_MB: AtomicUsize = AtomicUsize::new(0);
static BOOT_MTIME: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[repr(C, align(64))]
struct HartDiagSlot {
    last_tick: core::sync::atomic::AtomicU64,
    stage: AtomicUsize,
}

impl HartDiagSlot {
    const fn new() -> Self {
        Self {
            last_tick: core::sync::atomic::AtomicU64::new(0),
            stage: AtomicUsize::new(0),
        }
    }
}

static HART_DIAG: [HartDiagSlot; 16] = [const { HartDiagSlot::new() }; 16];

#[inline(always)]
fn hart_beat(hart_id: usize, mtime: u64, stage: usize) {
    if hart_id < 16 {
        let slot = &HART_DIAG[hart_id];
        let prev = slot.last_tick.load(Ordering::Relaxed);
        // Throttle L1/L2 dirty stores to ~50 Hz (20 ms) per hart to eliminate cross-cluster
        // CCI-550 coherence traffic while keeping the 5,000 ms `[STALL-DIAG]` detector accurate.
        if prev == 0 || mtime.wrapping_sub(prev) >= CLINT_FREQ / 50 {
            slot.last_tick.store(mtime, Ordering::Relaxed);
        }
        if slot.stage.load(Ordering::Relaxed) != stage {
            slot.stage.store(stage, Ordering::Relaxed);
        }
    }
}

#[inline(always)]
fn hart_stage(hart_id: usize, stage: usize) {
    if hart_id < 16 {
        let slot = &HART_DIAG[hart_id];
        if slot.stage.load(Ordering::Relaxed) != stage {
            slot.stage.store(stage, Ordering::Relaxed);
        }
    }
}
static HEAP_MAGIC: AtomicUsize = AtomicUsize::new(0);
const MAGIC_VAL: usize = 0xACE1FEED;
static NODE: spin::Mutex<Option<NodeWrapper>> = spin::Mutex::new(None);

const CLINT_FREQ: u64 = kernel_common::clint::FREQ;

#[inline]
fn seconds(s: u64) -> u64 {
    s * CLINT_FREQ
}

#[inline]
fn millis(ms: u64) -> u64 {
    ms * CLINT_FREQ / 1000
}

fn parse_hex_env(ptr: *const u8) -> Option<usize> {
    if ptr.is_null() {
        return None;
    }
    let mut val = 0_usize;
    unsafe {
        let mut p = ptr;
        // Skip leading '0x' or '0X' if present
        if *p == b'0' && (*p.add(1) == b'x' || *p.add(1) == b'X') {
            p = p.add(2);
        }
        let mut has_digits = false;
        while *p != 0 {
            let digit = match *p {
                b'0'..=b'9' => *p - b'0',
                b'a'..=b'f' => *p - b'a' + 10,
                b'A'..=b'F' => *p - b'A' + 10,
                _ => break,
            };
            val = (val << 4) | (digit as usize);
            p = p.add(1);
            has_digits = true;
        }
        if has_digits {
            Some(val)
        } else {
            None
        }
    }
}

fn parse_mac_str(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut count = 0;
    for part in s.split(':') {
        if count >= 6 {
            return None;
        }
        let byte = u8::from_str_radix(part.trim(), 16).ok()?;
        mac[count] = byte;
        count += 1;
    }
    if count == 6 {
        Some(mac)
    } else {
        None
    }
}

/// Default RAM address where `boot.cmd` fatloads `config.toml` (`0x103F00000`, 1 MB below kernel `_start`).
const CONFIG_RAM_ADDR: usize = 0x1_03F0_0000;
const CONFIG_RAM_MAX_LEN: usize = 64 * 1024;

/// Reads `config.toml` fatloaded into RAM by U-Boot (`0x10F00000`), or falls back
/// to the compile-time embedded `config.toml` if not present in RAM.
fn load_config_toml_str() -> &'static str {
    let addr = kernel_common::uboot::env_get("config_addr")
        .and_then(parse_hex_env)
        .unwrap_or(CONFIG_RAM_ADDR);

    let env_size = kernel_common::uboot::env_get("config_size")
        .and_then(parse_hex_env)
        .unwrap_or(0);

    invalidate_cache_range(addr, CONFIG_RAM_MAX_LEN);

    let ptr = addr as *const u8;
    let slice = unsafe {
        if env_size > 0 && env_size <= CONFIG_RAM_MAX_LEN {
            core::slice::from_raw_parts(ptr, env_size)
        } else {
            // Scan up to first NUL byte if `mw.b 0x10F00000 0 0x10000` was used
            let mut len = 0;
            while len < CONFIG_RAM_MAX_LEN {
                let b = core::ptr::read_volatile(ptr.add(len));
                if b == 0 || b == 0xFF {
                    break;
                }
                len += 1;
            }
            core::slice::from_raw_parts(ptr, len)
        }
    };

    if !slice.is_empty() {
        if let Ok(s) = core::str::from_utf8(slice) {
            if s.contains('[') && s.contains('=') {
                tracing::info!(
                    "[boot] Loaded config.toml from SD/RAM at {:#x} ({} bytes)",
                    addr,
                    slice.len()
                );
                return s;
            }
        }
    }

    tracing::warn!(
        "[boot] No valid config.toml in RAM at {:#x}, using embedded config.toml",
        addr
    );
    include_str!("../../config.toml")
}

#[inline]
pub fn clean_cache_range(addr: usize, len: usize) {
    let block_size = 64; // SpacemiT K3 (X100 / A100) cache line size is 64 bytes
    let start = addr & !(block_size - 1);
    let end = (addr + len + block_size - 1) & !(block_size - 1);
    let mut current = start;
    while current < end {
        unsafe {
            core::arch::asm!(
                "cbo.clean ({0})",
                in(reg) current,
                options(nostack)
            );
        }
        current += block_size;
    }
    // Also execute a memory fence to ensure the writes are ordered
    unsafe {
        core::arch::asm!("fence rw, rw", options(nostack));
    }
}

#[inline]
pub fn invalidate_cache_range(addr: usize, len: usize) {
    let block_size = 64;
    let start = addr & !(block_size - 1);
    let end = (addr + len + block_size - 1) & !(block_size - 1);
    let mut current = start;
    while current < end {
        unsafe {
            // Use cbo.flush (clean + invalidate) instead of cbo.inval because
            // cbo.inval in S-mode traps if M-mode firmware leaves menvcfg.CBIE == 0,
            // whereas cbo.flush is always permitted alongside cbo.clean (CBCFE == 1).
            core::arch::asm!(
                "cbo.flush ({0})",
                in(reg) current,
                options(nostack)
            );
        }
        current += block_size;
    }
    unsafe {
        core::arch::asm!("fence rw, rw", options(nostack));
    }
}


#[no_mangle]
pub static mut SECONDARY_HART_WAKE: [u32; 16] = [0; 16];

#[no_mangle]
pub extern "C" fn rust_main(
    hart_id: usize,
    _opaque: usize,
    jt_ptr: *const kernel_common::uboot::JumpTable,
    uboot_gp: usize,
) {
    // CRITICAL: Secondary harts (not Hart 1) must wait for boot to complete,
    // then grab the node from the global NODE static.
    // We do NOT use the Arc-via-opaque approach because:
    //   1. Arc::into_raw produces the same pointer for all clones (same allocation),
    //      causing Arc refcount corruption if any hart drops its copy.
    //   2. OpenSBI may not correctly relay a1 (opaque) to the target hart on all
    //      firmware versions.
    if hart_id != 1 {
        // Blind write 'S' (Secondary) upon entering rust_main
        kernel_common::uart::blind_write(b'S');

        // Wait for Hart 1 to fully complete its init AND release all global locks
        // (NODE, EXECUTOR) before secondary harts try to acquire them.
        let mut loop_cnt = 0;
        let flag_addr = &HART_DISPATCH_READY as *const _ as usize;
        while !HART_DISPATCH_READY.load(Ordering::SeqCst) {
            invalidate_cache_range(flag_addr, 8);
            core::hint::spin_loop();
            loop_cnt += 1;
            if loop_cnt % 1000000 == 0 {
                kernel_common::uart::blind_write(b'w');
            }
        }

        kernel_common::uart::blind_write(b'D'); // Done waiting

        // secondary_hart_main grabs node+exec from globals AFTER trap::init().
        secondary_hart_main(hart_id);
    }

    kernel_common::uart::print(b"[boot] rust_main started\n");
    // IMPORTANT: Determine the boot hart first using a .data variable
    let prev_boot_id =
        BOOT_HART_ID.compare_exchange(999, hart_id, Ordering::SeqCst, Ordering::SeqCst);

    if prev_boot_id.is_ok() {
        let pmic_ok = kernel_common::pmic_wdt::disable();
        kernel_common::uart::print(b"[boot] pmic_wdt disable: ");
        kernel_common::uart::print(if pmic_ok {
            b"ok"
        } else {
            b"FAILED (I2C timeout)"
        });
        kernel_common::uart::print(b"\r\n");

        // We are the first hart to boot. We MUST zero the BSS section!
        extern "C" {
            static mut _bss_start: u8;
            static mut _bss_end: u8;
        }
        unsafe {
            let bss_start = &raw mut _bss_start;
            let bss_end = &raw mut _bss_end;
            let len = bss_end as usize - bss_start as usize;
            core::ptr::write_bytes(bss_start, 0, len);
            clean_cache_range(bss_start as usize, len);
        }

        BOOT_COMPLETE.store(true, Ordering::SeqCst);

        // Now that BSS is zeroed, we can safely write to UBOOT_JT and UBOOT_GP (which live in BSS)
        unsafe {
            kernel_common::uboot::init(jt_ptr, uboot_gp);
        }
    } else {
        while !BOOT_COMPLETE.load(Ordering::SeqCst) {
            core::hint::spin_loop();
        }
    }

    if hart_id >= 16 {
        let _guard = uart::UART_LOCK.lock();
        uart::print_no_lock(b"[entry] ERROR: Invalid Hart ID\n");
        loop {}
    }

    {
        let _guard = uart::UART_LOCK.lock();
        uart::print_no_lock(b"[entry] Hart ");
        uart::print_usize_no_lock(hart_id);
        uart::print_no_lock(b" entered rust_main\n");
    }

    kernel_common::uart::print(b"RM-");
    {
        let _guard = uart::UART_LOCK.lock();
        uart::print_usize_no_lock(hart_id);
    }
    kernel_common::uart::print(b"\n");

    if prev_boot_id.is_ok() {
        boot_hart_main(hart_id);
    } else {
        loop {
            core::hint::spin_loop();
        }
    }
}

extern "C" {
    static _start: u8;
    static _start_secondary: u8;
}

struct NodeWrapper(pub Arc<Node>);

unsafe impl Send for NodeWrapper {}
unsafe impl Sync for NodeWrapper {}

fn boot_hart_main(hart_id: usize) {
    extern "C" {
        static _bss_start: u8;
        static _bss_end: u8;
        static _stack_bottom: u8;
        static _stack_top: u8;
        static _heap_start: u8;
    }

    let heap_start = (unsafe { &_heap_start as *const u8 as usize } + 15) & !15;
    let heap_end = kernel_common::soc::HEAP_END & !15;
    let heap_len = heap_end - heap_start;

    if HEAP_MAGIC.load(Ordering::SeqCst) != MAGIC_VAL {
        unsafe {
            ALLOCATOR.0.init(heap_start as *mut u8, heap_len);
        }
        HEAP_MAGIC.store(MAGIC_VAL, Ordering::SeqCst);
    }
    kernel_common::uart::print(b"[boot] heap init ok\n");

    kernel_common::logger::init();

    if !TRAP_INIT_COMPLETE.swap(true, Ordering::SeqCst) {
        trap::init();
    } else {
        // Warm reboot detected. Force-unlock critical system locks and reset
        // handshake flags so secondary harts re-wait properly.
        unsafe {
            kernel_common::uart::UART_LOCK.force_unlock();
            ALLOCATOR.0.force_unlock();
            kernel_common::net::NET.force_unlock();
            NODE.force_unlock();
            kernel_common::async_rt::EXECUTOR.force_unlock();
            for i in 0..kernel_common::storage::SHARD_COUNT {
                kernel_common::storage::SHARDS[i].force_unlock();
            }
        }
        // Reset handshake flags for the new boot cycle.
        HART_DISPATCH_READY.store(false, Ordering::SeqCst);
        NODE_INIT_COMPLETE.store(false, Ordering::SeqCst);
        trap::init();
    }
    kernel_common::watchdog::disable();
    {
        let _guard = uart::UART_LOCK.lock();
        uart::print_no_lock(b"[boot] logger+trap ok | uboot gp=");
        uart::print_hex_no_lock(kernel_common::uboot::gp_addr());
        uart::print_no_lock(b" jt=");
        uart::print_hex_no_lock(kernel_common::uboot::jt_addr());
        uart::print_no_lock(b"\n");
    }

    if let Some((old_x100_mv, new_x100_mv, a100_mv)) =
        kernel_common::pmic_wdt::align_k3_vdd_x100_950mv()
    {
        let _guard = uart::UART_LOCK.lock();
        uart::print_no_lock(b"[boot] au4562 vdd_x100: ");
        uart::print_usize_no_lock(old_x100_mv as usize);
        uart::print_no_lock(b"mV -> ");
        uart::print_usize_no_lock(new_x100_mv as usize);
        uart::print_no_lock(b"mV (vdd_a100=");
        uart::print_usize_no_lock(a100_mv as usize);
        uart::print_no_lock(b"mV)\n");
    } else {
        let _guard = uart::UART_LOCK.lock();
        uart::print_no_lock(b"[boot] au4562 vdd_x100: skipped\n");
    }

    let seed = kernel_common::sbi::get_time();
    rsnano_nullable_random::set_seed(seed);

    static LEADER_ELECTED: AtomicBool = AtomicBool::new(false);
    if !LEADER_ELECTED.swap(true, Ordering::SeqCst) {
        let config_str = load_config_toml_str();
        let daemon_toml = match rsnano_node::config::DaemonToml::from_toml_str(config_str) {
            Ok(toml) => toml,
            Err(e) => {
                tracing::warn!(
                    "[boot] WARNING: SD config.toml parse error ({}), falling back to embedded config.toml",
                    e
                );
                rsnano_node::config::DaemonToml::from_toml_str(include_str!("../../config.toml"))
                    .expect("Failed to parse embedded config.toml")
            }
        };

        if let Some(level) = daemon_toml
            .bare_metal
            .as_ref()
            .and_then(|bm| bm.log_level.as_deref())
        {
            kernel_common::logger::set_log_level(level);
            tracing::info!("[boot] Log level set to '{}'", level);
        }

        tracing::info!(
            "[boot] RS-Nano Bare Metal Node starting (Hart {})",
            hart_id
        );
        tracing::debug!(
            "[boot] BSS: {:#x} - {:#x} | Stack: {:#x} - {:#x}",
            unsafe { &_bss_start as *const u8 as usize },
            unsafe { &_bss_end as *const u8 as usize },
            unsafe { &_stack_bottom as *const u8 as usize },
            unsafe { &_stack_top as *const u8 as usize }
        );
        tracing::info!(
            "[boot] Heap: {:#x} - {:#x} ({} MB)",
            heap_start,
            heap_end,
            heap_len / 1024 / 1024
        );

        kernel_common::hdmi_fb::init();

        #[cfg(feature = "block-test")]
        let network = rsnano_core::Networks::NanoDevNetwork;
        #[cfg(not(feature = "block-test"))]
        let network = daemon_toml.network_or(rsnano_core::Networks::NanoLiveNetwork);
        tracing::info!("[boot] Using network: {}", network.as_str());

        let mut daemon_config = rsnano_node::config::DaemonConfig::new2(network, 16);
        daemon_config.rpc_enable = true;
        daemon_config.merge_toml(&daemon_toml);

        // Apply bare-metal network configuration before initializing U-Boot networking
        {
            let mut net_cfg = kernel_common::net::get_net_config();
            net_cfg.peering_port = daemon_config.node.network.listening_port;
            net_cfg.rpc_port = daemon_config.rpc.port;
            net_cfg.rpc_enable = daemon_config.rpc_enable;
            net_cfg.rpc_enable_control = daemon_config.rpc.enable_control;

            if let Some(bm) = &daemon_toml.bare_metal {
                if let Some(mac_str) = &bm.mac_address {
                    if let Some(mac) = parse_mac_str(mac_str) {
                        net_cfg.mac = mac;
                    }
                }
                if let Some(ip_str) = &bm.ipv4_address {
                    if let Ok(ip) = core::net::Ipv4Addr::from_str(ip_str) {
                        net_cfg.ipv4 = ip.octets();
                    }
                }
                if let Some(prefix) = bm.ipv4_prefix_len {
                    net_cfg.prefix_len = prefix;
                }
                if let Some(gw_str) = &bm.gateway {
                    if let Ok(gw) = core::net::Ipv4Addr::from_str(gw_str) {
                        net_cfg.gateway = gw.octets();
                    }
                }
                if let Some(dns_str) = &bm.dns_server {
                    if let Ok(dns) = core::net::Ipv4Addr::from_str(dns_str) {
                        net_cfg.dns_server = dns.octets();
                    }
                }
                if let Some(dash_en) = bm.dashboard_enable {
                    net_cfg.dashboard_enable = dash_en;
                }
                if let Some(dash_port) = bm.dashboard_port {
                    net_cfg.dashboard_port = dash_port;
                }
                if let Some(w_en) = bm.dashboard_wallet_enabled {
                    net_cfg.dashboard_wallet_enabled = w_en;
                }
                if let Some(p_en) = bm.dashboard_pos_enable {
                    net_cfg.dashboard_pos_enable = p_en;
                }
            }
            if let Some(dash) = &daemon_toml.dashboard {
                if let Some(dash_en) = dash.dashboard_enable {
                    net_cfg.dashboard_enable = dash_en;
                }
                if let Some(dash_port) = dash.dashboard_port {
                    net_cfg.dashboard_port = dash_port;
                }
                if let Some(w_en) = dash.dashboard_wallet_enabled {
                    net_cfg.dashboard_wallet_enabled = w_en;
                }
                if let Some(p_en) = dash.dashboard_pos_enable {
                    net_cfg.dashboard_pos_enable = p_en;
                }
            }
            kernel_common::net::set_net_config(net_cfg);
        }

        tracing::debug!("[boot] net init...");
        kernel_common::uart::print(b"[boot] net init starting...\n");
        let net_ctx = kernel_common::net::init_uboot_net();
        kernel_common::uart::print(if net_ctx.is_some() {
            b"[boot] net init: link up\n"
        } else {
            b"[boot] net init: link down (continuing offline)\n"
        });
        tracing::debug!("[boot] net init done");
        if let Some(ctx) = net_ctx {
            *kernel_common::net::NET.lock() = Some(ctx);
        }

        let wipe_requested = daemon_toml
            .bare_metal
            .as_ref()
            .and_then(|bm| bm.wipe_blocks)
            .unwrap_or(false);

        #[cfg(feature = "block-test")]
        let wipe_requested = true;

        let pruning_requested = daemon_toml
            .node
            .as_ref()
            .and_then(|n| n.experimental.as_ref())
            .and_then(|e| e.enable_pruning)
            .unwrap_or(false);
        kernel_common::storage::set_pruning_mode(pruning_requested);

        kernel_common::uart::print(b"[boot] storage init starting...\n");
        kernel_common::storage::init_uboot_blk_with_wipe(wipe_requested);
        kernel_common::uart::print(b"[boot] storage init ok\n");

        let exec = kernel_common::async_rt::Executor::new();
        kernel_common::async_rt::set_global_executor(exec.clone());

        let mut config = daemon_config.node;
        if network == rsnano_core::Networks::NanoLiveNetwork
            && config.representative_vote_weight_minimum < rsnano_core::Amount::nano(10)
        {
            config.representative_vote_weight_minimum = rsnano_core::Amount::nano(10);
        }
        config.bootstrap.max_requests = config.bootstrap.max_requests.min(4096);
        config.bootstrap.channel_limit = config.bootstrap.channel_limit.min(64);
        config.bootstrap.rate_limit = config.bootstrap.rate_limit.max(1500).min(10000);
        config.bootstrap.frontier_rate_limit = config.bootstrap.frontier_rate_limit.max(16).min(64);
        config.bootstrap.frontier_scan.cooldown = core::time::Duration::from_millis(250);
        config.bootstrap.request_timeout = config
            .bootstrap
            .request_timeout
            .min(core::time::Duration::from_secs(15));
        config.priority_bucket.reserved_elections = config.priority_bucket.reserved_elections.max(250);
        config.priority_bucket.max_elections = config.priority_bucket.max_elections.max(1500);
        config.optimistic_scheduler.optimistic_limit_percentage =
            config.optimistic_scheduler.optimistic_limit_percentage.max(50);
        config.block_processor.batch_size = config.block_processor.batch_size.max(2048);
        let preconfigured_peers = config.preconfigured_peers.clone();

        let mut flags = rsnano_node::config::NodeFlags::new();
        flags.enable_pruning = daemon_toml
            .node
            .as_ref()
            .and_then(|n| n.experimental.as_ref())
            .and_then(|e| e.enable_pruning)
            .unwrap_or(false);
        if flags.enable_pruning && config.enable_voting {
            tracing::warn!(
                "[boot] Notice: disabling enable_voting because enable_pruning is enabled"
            );
            config.enable_voting = false;
        }
        flags.enable_voting = config.enable_voting;

        let event_handlers = alloc::sync::Arc::new(spin::Mutex::new(
            rsnano_node::CompositeNodeEventHandler::default(),
        ));
        let event_sink = {
            let eh = event_handlers.clone();
            alloc::sync::Arc::new(move |event| {
                eh.lock().handle(&event);
            })
        };

        let mut node = rsnano_node::NodeBuilder::new(network)
            .resolver(alloc::sync::Arc::new(BareMetalDnsResolver))
            .event_sink(event_sink)
            .flags(flags.clone())
            .config(config)
            .finish()
            .expect("Failed to initialize node");

        let websocket_server = rsnano_websocket_server::create_websocket_server(
            node.config.websocket_config.clone(),
            &node,
            &mut event_handlers.lock(),
        );

        tracing::debug!("[boot] node.start() starting...");
        node.start();
        if let Some(ws) = &websocket_server {
            use rsnano_websocket_server::WebsocketListenerExt;
            ws.start();
            // Poll the newly spawned `WebsocketListener` task once on the boot hart so
            // `ctx.tcp_handle` transitions to `State::Listen` before `clean_cache_range`
            // flushes the heap/executor queues to DRAM for secondary worker harts.
            let _ = exec.run_once(0);
            let _ = exec.run_once(3);
            let _ = exec.run_once(4);
            tracing::info!(
                "[boot] websocket server started on port {}",
                ws.listening_port()
            );
        }
        tracing::info!("[boot] node.start() completed!");

        // Connect immediately and persist any IPv4 preconfigured_peers from config.toml
        #[cfg(not(feature = "block-test"))]
        for peer in &preconfigured_peers {
            if let Ok(ip) = core::net::Ipv4Addr::from_str(&peer.address) {
                tracing::debug!("[boot] adding peer {}:{}...", peer.address, peer.port);
                let addr_v6 = ip.to_ipv6_mapped();
                let socket_addr = core::net::SocketAddrV6::new(addr_v6, peer.port, 0, 0);

                node.ledger
                    .store
                    .peer
                    .put(socket_addr, rsnano_nullable_clock::SystemTime::now());

                let _ = node.peer_connector.connect_to(socket_addr);
            }
        }
        #[cfg(feature = "block-test")]
        let _ = &preconfigured_peers;

        let node_arc = alloc::sync::Arc::new(node);
        {
            *NODE.lock() = Some(NodeWrapper(node_arc.clone()));
        }

        kernel_common::storage::flush_all_shards();

        #[cfg(feature = "block-test")]
        run_deterministic_block_test(&node_arc, &exec);

        // Signal secondary harts that the node is ready BEFORE starting them,
        // so harts that boot quickly don't spin past the flag before it's set.
        NODE_INIT_COMPLETE.store(true, Ordering::SeqCst);

        // On the SpacemiT K1 multi-cluster design, RISC-V fence is NOT sufficient for
        // cross-cluster cache visibility. We must flush all shared state (statics, locks,
        // AND heap contents) from Cluster 0's cache to DRAM BEFORE waking Cluster 1 harts.
        //
        // CRITICAL: Arc<T> inner data (e.g. Arc<Mutex<BootstrapState>>) lives in the HEAP,
        // not in BSS. Without flushing the heap before secondary harts dereference Arc<T>,
        // Cluster 1 harts can read stale DRAM lines.
        let start_addr = unsafe { &_start as *const u8 as usize };
        let image_end = unsafe { &_bss_end as *const u8 as usize };
        clean_cache_range(start_addr, image_end.saturating_sub(start_addr));

        {
            let (heap_start, heap_total) = ALLOCATOR.0.managed_range();
            if heap_total > 0 {
                clean_cache_range(heap_start, heap_total);
            }
        }

        // Signal secondary harts: all state is ready; flush BSS and flag to DRAM.
        HART_DISPATCH_READY.store(true, Ordering::SeqCst);
        unsafe {
            let bss_start = &_bss_start as *const u8 as usize;
            let bss_end = &_bss_end as *const u8 as usize;
            let len = bss_end - bss_start;
            clean_cache_range(bss_start, len);
        }
        let flag_addr = &HART_DISPATCH_READY as *const _ as usize;
        clean_cache_range(flag_addr, 8);

        tracing::info!("[boot] Starting secondary harts...");
        let secondary_start_addr = unsafe { &_start_secondary as *const u8 as usize };

        // Physical Hart 0 is the U-Boot boot hart (running as Logical Hart 1: Maint+Net).
        // Start Physical Harts 1..16 at `_start_secondary`, where Physical Hart 1 maps to
        // Logical Hart 0 (VoteProc) and Physical Harts 2..15 map to Logical Harts 2..15.
        for phys_id in 1..16 {
            let logical_id = if phys_id == 1 { 0 } else { phys_id };
            let (initial_err, initial_status) = kernel_common::sbi::hart_get_status(phys_id);
            tracing::debug!(
                "[boot] Starting Physical Hart {} -> Logical Hart {} (initial err={}, status={})...",
                phys_id,
                logical_id,
                initial_err,
                initial_status
            );

            let (err, _) = kernel_common::sbi::hart_start(phys_id, secondary_start_addr, 0);

            // Send wakeup IPI in case firmware leaves the hart in START_PENDING state.
            kernel_common::sbi::send_ipi(1 << phys_id, 0);

            // Wait up to ~1s for it to leave START_PENDING (status=2)
            let mut status;
            let mut err_status;
            let start_mtime = kernel_common::clint::mtime();
            loop {
                let (es, st) = kernel_common::sbi::hart_get_status(phys_id);
                err_status = es;
                status = st;
                if status != 2 {
                    break;
                }
                if kernel_common::clint::mtime() - start_mtime > 100_000_000 {
                    break;
                }
                core::hint::spin_loop();
            }

            let wake_addr = unsafe { &SECONDARY_HART_WAKE[logical_id] as *const u32 as usize };
            invalidate_cache_range(wake_addr, 4);
            let wake_val = unsafe { core::ptr::read_volatile(&SECONDARY_HART_WAKE[logical_id]) };

            tracing::debug!(
                "[boot] Physical Hart {} (Logical Hart {}) start result: err={}, get_status_err={}, status={}, wake={}",
                phys_id,
                logical_id,
                err,
                err_status,
                status,
                wake_val
            );
        }
        kernel_common::watchdog::enable();
    } else {
        // Other harts wait for the leader to finish node setup
        while !NODE_INIT_COMPLETE.load(Ordering::SeqCst) {
            core::hint::spin_loop();
        }
    }

    let node_arc = {
        let _intr = kernel_common::uart::InterruptGuard::new();
        let lock = NODE.lock();
        lock.as_ref().expect("Node not initialized").0.clone()
    };

    let exec = kernel_common::async_rt::EXECUTOR
        .lock()
        .as_ref()
        .expect("Executor not initialized")
        .clone();

    tracing::debug!("[boot] Entering task loop for Hart {}...", hart_id);

    dispatch_hart_task(hart_id, node_arc, exec);
}

fn secondary_hart_main(hart_id: usize) -> ! {
    // Initialize trap vector for this hart BEFORE touching any global locks.
    kernel_common::trap::init();

    // Hart 1 has flushed kernel, heap, and BSS to DRAM and released all global locks
    // before setting HART_DISPATCH_READY.
    let node_arc = {
        let lock = NODE.lock();
        lock.as_ref()
            .expect("[PANIC] Node not initialized on secondary hart")
            .0
            .clone()
    };
    let exec = kernel_common::async_rt::EXECUTOR
        .lock()
        .as_ref()
        .expect("[PANIC] Executor not initialized on secondary hart")
        .clone();

    // Diagnostic E: We acquired the globals and are about to start the task loop
    kernel_common::uart::blind_write(b'E');

    dispatch_hart_task(hart_id, node_arc, exec);
}

/// Estimated core clock per hart (MHz), measured once at dispatch with a dependent integer
/// add chain timed against the 24 MHz CLINT `mtime`. Read-only diagnostic: no clock, CSR or
/// peripheral configuration is touched. A dependent `add` chain retires at most one add per
/// cycle on both in-order and out-of-order cores, so adds/us approximates MHz (lower bound).
static HART_MHZ: [core::sync::atomic::AtomicU64; 16] = [const { core::sync::atomic::AtomicU64::new(0) }; 16];

fn measure_hart_mhz() -> u64 {
    const ITERS: usize = 100_000;
    const ADDS_PER_ITER: u64 = 32;
    let t0 = kernel_common::clint::mtime();
    let mut acc: u64 = 1;
    let mut n = ITERS;
    // SAFETY: pure register arithmetic; no memory access, no CSR writes.
    unsafe {
        core::arch::asm!(
            "2:",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}", "add {a}, {a}, {a}",
            "addi {n}, {n}, -1",
            "bnez {n}, 2b",
            a = inout(reg) acc,
            n = inout(reg) n,
            options(nomem, nostack),
        );
    }
    let _ = (acc, n);
    let ticks = kernel_common::clint::mtime().saturating_sub(t0).max(1);
    // adds / us = (ITERS * ADDS) / (ticks / CLINT_FREQ * 1e6)
    (ITERS as u64 * ADDS_PER_ITER) * CLINT_FREQ / (ticks * 1_000_000)
}

/// Opportunistic block-signature verification on an idle X100 hart, with per-hart accounting
/// in the same `CRYPTO_SIG_*` counters as the A100 workers.
#[inline]
fn timed_help_verify(node_arc: &Arc<Node>, hart_id: usize, sync_only: bool) -> usize {
    let t = kernel_common::clint::mtime();
    let n = if sync_only {
        node_arc.signature_checker.help_verify_sync()
    } else {
        node_arc.signature_checker.help_verify()
    };
    if n > 0 {
        CRYPTO_SIG_TICKS[hart_id].fetch_add(kernel_common::clint::mtime() - t, Ordering::Relaxed);
        CRYPTO_SIG_N[hart_id].fetch_add(n as u64, Ordering::Relaxed);
    }
    n
}

fn dispatch_hart_task(
    hart_id: usize,
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
) -> ! {
    HART_MHZ[hart_id].store(measure_hart_mhz(), Ordering::Relaxed);
    match hart_id {
        // CLUSTER 0 (X100 @ 2.4 GHz, VLEN=256, 2 MB Shared L2 - 10GbE Ingress, Message Decoding, Bootstrap & Votes)
        0 => run_vote_processor_loop(node_arc, exec, hart_id),
        1 => run_maintenance_and_network_loop(node_arc, exec, hart_id),
        2 => run_message_processor_loop(node_arc, exec, hart_id),
        3 => run_unchecked_and_bootstrap_loop(node_arc, exec, hart_id),
        // CLUSTER 1 (X100 @ 2.4 GHz, VLEN=256, 2 MB Shared L2 - Consensus & 3-Stripe 64-Shard Ledger Storage)
        4 => run_consensus_and_elections_loop(node_arc, exec, hart_id),
        5 => run_ledger_b_loop(node_arc, exec, hart_id),
        6 => run_ledger_a_loop(node_arc, exec, hart_id),
        7 => run_ledger_c_and_wal_loop(node_arc, exec, hart_id),
        // CLUSTERS 2 & 3 (A100 @ 2.0 GHz, VLEN=1024 - 16-Way Vector Crypto Engines & HDMI Dashboard)
        8..=14 => run_a100_crypto_worker_loop(node_arc, exec, hart_id),
        15 => run_hdmi_display_and_monitor_loop(node_arc, exec, hart_id),
        _ => {
            tracing::warn!(
                "[boot] Hart {}: Reserved/unassigned, entering parking loop",
                hart_id
            );
            loop {
                core::hint::spin_loop();
            }
        }
    }
}

#[inline(always)]
fn adaptive_pause_backoff(worked: bool, idle_spins: &mut u32) {
    kernel_common::uboot::eth_check_tx_stall();
    if worked {
        *idle_spins = 1;
    } else {
        for _ in 0..*idle_spins {
            // Compiles to the RISC-V `pause` instruction (0x0100000F) via `+zihintpause`,
            // delaying subsequent instruction decode and suppressing interconnect thrashing.
            core::hint::spin_loop();
        }
        if *idle_spins < 2048 {
            *idle_spins <<= 1;
        }
    }
}

fn run_consensus_and_elections_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 4: Consensus, AEC & Election Schedulers loop enter");
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut last_aec_voter_tick = kernel_common::clint::mtime();
    let mut last_scheduler_tick = kernel_common::clint::mtime();
    let mut last_online_weight_tick = kernel_common::clint::mtime();
    let mut last_rep_tel_tick = kernel_common::clint::mtime();
    let loop_start = kernel_common::clint::mtime();
    let mut last_recount_step = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x40);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_online_weight_tick > seconds(2) {
            hart_stage(hart_id, 0x45);
            if let Some(mut guard) = node_arc.online_weight_calculation.try_lock() {
                let cancel_token = rsnano_core::utils::CancellationToken::new();
                guard.tick(&cancel_token);
            }
            last_online_weight_tick = mtime;
        }

        if mtime - last_rep_tel_tick > seconds(15) {
            hart_stage(hart_id, 0x46);
            node_arc.tick_rep_and_telemetry();
            last_rep_tel_tick = mtime;
        }

        // 0. On-demand ledger recount & consensus-safe structural self-repair
        //    Only starts when explicitly triggered via `/api/recount_start` or `/api/recount_repair`,
        //    or automatically when `auto_repair = true` detects counter drift (`confirmed > blocks`).
        //    Avoids multi-hour full-table recount sweeps on every clean boot of a 100+ GB ledger
        //    (hybrid `BacklogScan` discovers unconfirmed accounts without requiring a boot recount).
        if mtime - last_recount_step > millis(5)
            && mtime - loop_start > seconds(10)
            && node_arc.inbound_message_queue.is_empty_relaxed()
            && node_arc.block_processor.try_total_queue_len() == Ok(0)
            && node_arc.confirming_set.try_len() == Some(0)
        {
            hart_stage(hart_id, 0x41);
            let auto_repair = node_arc.config.enable_auto_repair;
            let mut to_bootstrap = alloc::vec::Vec::new();
            if let Some(mut rc) = rsnano_ledger::LEDGER_RECOUNT.try_lock() {
                if !rc.started {
                    let drift_detected = auto_repair
                        && node_arc.ledger.confirmed_count() > node_arc.ledger.block_count();
                    if rc.repair_requested || drift_detected {
                        rc.start_repair(&node_arc.ledger.store, mtime);
                        tracing::info!(
                            "[recount] Structural self-repair & counter recount started (requested={}, drift={})",
                            rc.repair_requested,
                            drift_detected
                        );
                    } else if rc.read_only_requested {
                        rc.start(&node_arc.ledger.store, mtime);
                        tracing::info!("[recount] Read-only ledger recount started");
                    }
                } else if rc.done
                    && auto_repair
                    && mtime.saturating_sub(rc.end_tick) > seconds(60)
                    && node_arc.ledger.confirmed_count() > node_arc.ledger.block_count()
                {
                    rc.start_repair(&node_arc.ledger.store, mtime);
                    tracing::warn!(
                        "[recount] Counter drift detected (confirmed={} > blocks={}); starting idle structural self-repair",
                        node_arc.ledger.confirmed_count(),
                        node_arc.ledger.block_count()
                    );
                }
                if rc.is_running() {
                    let more = node_arc.ledger.recount_step(&mut rc, 1024, mtime);
                    if !rc.bootstrap_accounts.is_empty() {
                        to_bootstrap = core::mem::take(&mut rc.bootstrap_accounts);
                    }
                    if !more {
                        tracing::info!(
                            "[recount] done: accounts={} sum_block_count={} sum_conf_height={} (cached block_count={} confirmed_count={})",
                            rc.accounts,
                            rc.sum_block_count,
                            rc.sum_conf_height,
                            rc.end_block_count,
                            rc.end_confirmed_count
                        );
                    }
                }
            }
            for acc in to_bootstrap {
                node_arc.bootstrapper.prioritize_account(&acc);
            }
            last_recount_step = mtime;
        }

        // 1. Drive AEC voter and ticker every 300ms (matching RSNano's aec_loop_interval)
        if mtime - last_aec_voter_tick > millis(300) {
            hart_stage(hart_id, 0x42);
            let mut aec_voter = node_arc.aec_voter.lock();
            let mut aec_ticker = node_arc.aec_ticker.lock();
            let cancel_token = rsnano_core::utils::CancellationToken::new();
            rsnano_core::utils::Tickable::tick(&mut *aec_voter, &cancel_token);
            rsnano_core::utils::Tickable::tick(&mut *aec_ticker, &cancel_token);
            last_aec_voter_tick = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 4 (Consensus) | Iters: {} | Active: {}",
                iterations,
                node_arc.active.read().len()
            );
            last_heartbeat = mtime;
            iterations = 0;
        }

        let mut worked = false;

        // 2. Drive priority & periodic election schedulers (co-located in Cluster 1 L2)
        hart_stage(hart_id, 0x43);
        if node_arc.election_schedulers.priority.run_if_notified() {
            worked = true;
        }
        if mtime - last_scheduler_tick > millis(100) {
            let catching_up = node_arc.bootstrapper.is_catching_up();
            let aec_limit = if catching_up { 512 } else { 4096 };
            let scan_due = !catching_up || (mtime - last_scheduler_tick > millis(500));
            if scan_due {
                let non_hinted_active = {
                    let active = node_arc.active.read();
                    active.len().saturating_sub(
                        active.count_by_behavior(
                            rsnano_node::consensus::election::ElectionBehavior::Hinted,
                        ),
                    )
                };
                if non_hinted_active < aec_limit
                    && node_arc.election_schedulers.priority.len() < 512
                    && node_arc.ledger.has_unconfirmed_backlog_work()
                {
                    if let Some(mut guard) = node_arc.backlog_scan.try_lock() {
                        guard.run_once();
                    }
                }
                node_arc.election_schedulers.run_once();
                last_scheduler_tick = mtime;
                worked = true;
            }
        }

        // 3. Drive request aggregator & vote generators
        if node_arc.vote_generators.voting_enabled() {
            if node_arc.request_aggregator.run_once() {
                worked = true;
            }
            if node_arc.vote_generators.run_once() {
                worked = true;
            }
        }
        for _ in 0..16 {
            if exec.run_once(hart_id) {
                worked = true;
            } else {
                break;
            }
        }
        if !node_arc.signature_checker.is_empty_relaxed() {
            if timed_help_verify(&node_arc, hart_id, false) > 0 {
                worked = true;
            }
        }
        if rsnano_node::block_processing::try_drop_deferred_batch() {
            worked = true;
        }

        adaptive_pause_backoff(worked, &mut idle_spins);
        iterations += 1;
    }
}

fn run_vote_processor_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 0: Vote Processor & Async Executor loop enter");
    let ed4_fail = rsnano_sha::ed25519::self_test_4();
    if ed4_fail == 0 {
        tracing::info!("[boot] Hart 0 (X100 VLEN=256): 4-way Fe51x4 Ed25519 self-test OK");
    } else {
        tracing::error!("[boot] Hart 0 (X100): Fe51x4 Ed25519 self-test FAILED ({:#x})", ed4_fail);
    }
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x01);

        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::heartbeat_hart0(mtime);
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 0 (VoteProc) | Iters: {}",
                iterations
            );
            last_heartbeat = mtime;
            iterations = 0;
        }

        let mut worked = false;
        kernel_common::watchdog::set_hart0_stage(1);
        if node_arc.vote_cache_processor.run_once() {
            worked = true;
        }
        kernel_common::watchdog::set_hart0_stage(2);
        for _ in 0..4 {
            if node_arc.vote_processor.run_once() {
                worked = true;
                let now_h0 = kernel_common::clint::mtime();
                if now_h0 - last_watchdog > seconds(1) {
                    kernel_common::watchdog::heartbeat_hart0(now_h0);
                    kernel_common::watchdog::kick();
                    last_watchdog = now_h0;
                }
            } else {
                break;
            }
        }
        kernel_common::watchdog::set_hart0_stage(6);
        if node_arc.config.enable_vote_rebroadcast && node_arc.vote_rebroadcaster.run_once() {
            worked = true;
        }
        kernel_common::watchdog::set_hart0_stage(7);
        for _ in 0..16 {
            if exec.run_once(hart_id) {
                worked = true;
                let now_h0 = kernel_common::clint::mtime();
                if now_h0 - last_watchdog > seconds(1) {
                    kernel_common::watchdog::heartbeat_hart0(now_h0);
                    kernel_common::watchdog::kick();
                    last_watchdog = now_h0;
                }
            } else {
                break;
            }
        }
        kernel_common::watchdog::set_hart0_stage(8);
        // Help verify one 4-lane batch (~0.3 ms) per loop pass even when votes/executor tasks ran,
        // so Hart 0's spare capacity is not lost to light executor traffic (e.g. RPC polling).
        if !node_arc.signature_checker.is_empty_relaxed() {
            if timed_help_verify(&node_arc, hart_id, false) > 0 {
                worked = true;
            }
        }
        kernel_common::watchdog::set_hart0_stage(9);
        if !worked && rsnano_node::block_processing::try_drop_deferred_batch() {
            worked = true;
        }
        kernel_common::watchdog::set_hart0_stage(0);
        adaptive_pause_backoff(worked, &mut idle_spins);
        iterations += 1;
    }
}

fn run_message_processor_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 2: Dedicated MessageProcessor (10GbE Deserialization) loop enter");
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut verified_count = 0usize;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x20);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 2 (MsgProc) | Iters: {} | SyncAssisted: {}",
                iterations,
                verified_count
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;

        // 1. Drain inbound 10GbE network messages into BlockProcessorQueue & bg_tasks first so
        // wire bursts keep BlockProcessorQueue at full 2,048-block batch size and keep all A100
        // crypto workers saturated without smoltcp TCP receive-window stalls.
        if !node_arc.inbound_message_queue.is_empty_relaxed() {
            let hp1 = kernel_common::clint::mtime();
            for _ in 0..16 {
                if rsnano_node::transport::MessageProcessor::run_batch(&node_arc.message_processor) {
                    worked = true;
                } else {
                    break;
                }
            }
            HART1_PROF[1].fetch_add(kernel_common::clint::mtime() - hp1, Ordering::Relaxed);
        }

        // 2. Once wire deserialization has drained, assist with synchronous & background signatures
        if node_arc.inbound_message_queue.is_empty_relaxed() {
            if node_arc.signature_checker.has_sync_tasks() {
                let n = timed_help_verify(&node_arc, hart_id, true);
                if n > 0 {
                    worked = true;
                    verified_count = verified_count.wrapping_add(n);
                }
            } else if !node_arc.signature_checker.is_empty_relaxed() {
                let n = timed_help_verify(&node_arc, hart_id, false);
                if n > 0 {
                    worked = true;
                    verified_count = verified_count.wrapping_add(n);
                }
            }
        }

        let _ = (&exec, hart_id);
        adaptive_pause_backoff(worked, &mut idle_spins);
        iterations += 1;
    }
}

fn run_unchecked_and_bootstrap_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 3: UncheckedMap Drainer & BootstrapServer loop enter");
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x30);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 3 (Unchecked+Boot) | Iters: {} | Unchecked: {}",
                iterations,
                node_arc.unchecked.len()
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;

        // 1. Drain satisfied unchecked block dependencies into BlockProcessorQueue
        if !node_arc.unchecked.is_empty()
            && node_arc.unchecked.buffer_count() > 0
            && node_arc.confirming_set.len() < 16_384
        {
            node_arc.unchecked.run_once();
            worked = true;
        }

        // 2. Service bootstrap server requests
        if node_arc.bootstrap_server.run_once() {
            worked = true;
        }

        // 3. Drive async executor tasks (bootstrap outbound queries & TCP sockets)
        for _ in 0..8 {
            if exec.run_once(hart_id) {
                worked = true;
            } else {
                break;
            }
        }

        // 4. Assist with signature verification: synchronous tasks first (Hart 6 is waiting),
        // otherwise pre-verify queued background tasks. One 4-lane batch (~0.3 ms) per loop pass
        // keeps unchecked draining / bootstrap serving responsive.
        if node_arc.signature_checker.has_sync_tasks() {
            if timed_help_verify(&node_arc, hart_id, true) > 0 {
                worked = true;
            }
        } else if !node_arc.signature_checker.is_empty_relaxed() {
            if timed_help_verify(&node_arc, hart_id, false) > 0 {
                worked = true;
            }
        }
        if !worked && rsnano_node::block_processing::try_drop_deferred_batch() {
            worked = true;
        }

        adaptive_pause_backoff(worked, &mut idle_spins);
        iterations += 1;
    }
}

fn run_a100_crypto_worker_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!(
        "[boot] Hart {}: A100 VLEN=1024 16-Way Vector Crypto Worker loop enter",
        hart_id
    );
    if hart_id == 14 {
        kernel_common::storage::wal::set_wal_bg_dedicated_hart(true);
        kernel_common::storage::wal::set_wal_bg_online(true);
    }
    if hart_id == 8 {
        let b2_fail = rsnano_sha::blake2b::self_test();
        let ed_fail = rsnano_sha::ed25519::self_test();
        if b2_fail == 0 && ed_fail == 0 {
            tracing::info!(
                "[boot] Hart 8 (A100 VLEN=1024={}): 16-way Blake2b & Fe51x16 Ed25519 self-test OK",
                rsnano_sha::blake2b::has_vlen_1024()
            );
        } else {
            tracing::error!(
                "[boot] Hart 8 (A100): SIMD self-test FAILED (blake2b={:#x}, ed25519={:#x})",
                b2_fail,
                ed_fail
            );
        }
    }
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut verified_count = 0usize;
    let mut vote_verified_count = 0usize;
    let mut pow_chunks = 0usize;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x80);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart {} (A100 Crypto) | Iters: {} | BlkSig: {} | VoteSig: {} | PoWChunks: {}",
                hart_id,
                iterations,
                verified_count,
                vote_verified_count,
                pow_chunks
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;

        // 1. Highest priority: synchronous BlockBatchProcessor 16-way Ed25519 tasks
        while node_arc.signature_checker.has_sync_tasks() {
            let t_sig = kernel_common::clint::mtime();
            let n = node_arc.signature_checker.help_verify();
            if n > 0 {
                CRYPTO_SIG_TICKS[hart_id].fetch_add(kernel_common::clint::mtime() - t_sig, Ordering::Relaxed);
                CRYPTO_SIG_N[hart_id].fetch_add(n as u64, Ordering::Relaxed);
                worked = true;
                verified_count = verified_count.wrapping_add(n);
            } else {
                break;
            }
        }

        // 2. Dedicated background NVMe WAL + VLOG tail + Home-Page DMA Flush on Hart 14
        // (runs on exclusive NVMe Queue 3 while Harts 5, 6, 7 stay 100% in 3-stripe mode).
        if hart_id == 14 {
            hart_stage(hart_id, 0x82);
            if kernel_common::storage::wal::try_run_wal_bg_flush() {
                worked = true;
            }
            hart_stage(hart_id, 0x80);
        }

        // 3. Consensus ConfirmAck 16-way vote hashing & Ed25519 pre-verification for Hart 0
        if node_arc.vote_processor.has_unverified_work() {
            for _ in 0..4 {
                let t_vote = kernel_common::clint::mtime();
                let n = node_arc.vote_processor.help_verify();
                if n > 0 {
                    CRYPTO_VOTE_TICKS[hart_id].fetch_add(kernel_common::clint::mtime() - t_vote, Ordering::Relaxed);
                    worked = true;
                    vote_verified_count = vote_verified_count.wrapping_add(n);
                } else {
                    break;
                }
                if node_arc.signature_checker.has_sync_tasks() {
                    break;
                }
            }
        }

        // 3. Cooperative 16-way VLEN=1024 PoW generation (`WorkPool` / RPC / local wallet)
        if rsnano_node::work_has_active_job() {
            for _ in 0..2 {
                if rsnano_node::work_try_help_chunk() {
                    worked = true;
                    pow_chunks = pow_chunks.wrapping_add(1);
                } else {
                    break;
                }
                if node_arc.signature_checker.has_sync_tasks() {
                    break;
                }
            }
        }

        // 4. Background block signature pre-verification
        if !node_arc.signature_checker.is_empty_relaxed() {
            for _ in 0..8 {
                let t_sig = kernel_common::clint::mtime();
                let n = node_arc.signature_checker.help_verify();
                if n > 0 {
                    CRYPTO_SIG_TICKS[hart_id].fetch_add(kernel_common::clint::mtime() - t_sig, Ordering::Relaxed);
                    CRYPTO_SIG_N[hart_id].fetch_add(n as u64, Ordering::Relaxed);
                    worked = true;
                    verified_count = verified_count.wrapping_add(n);
                } else {
                    break;
                }
            }
        }

        let _ = &exec;
        if worked {
            idle_spins = 1;
        } else {
            // Sub-microsecond (`64 * pause`) wake granularity when crypto work arrives, while
            // letting all 7 A100 VLEN=1024 workers settle into deep `zihintpause` backoff (up to
            // `4096 * pause`) during NVMe-bound out-of-core I/O to minimize Cluster 2/3 VRM power.
            let mut rem = idle_spins;
            while rem > 0 {
                let chunk = rem.min(64);
                for _ in 0..chunk {
                    core::hint::spin_loop();
                }
                rem -= chunk;
                if rem > 0
                    && (node_arc.signature_checker.has_sync_tasks()
                        || (hart_id == 14 && kernel_common::storage::wal::is_wal_bg_pending())
                        || !node_arc.signature_checker.is_empty_relaxed()
                        || node_arc.vote_processor.has_unverified_work()
                        || rsnano_node::work_has_active_job())
                {
                    idle_spins = 1;
                    break;
                }
            }
            if idle_spins < 4096 {
                idle_spins <<= 1;
            }
        }
        iterations += 1;
    }
}

fn run_ledger_b_loop(
    node_arc: Arc<Node>,
    _exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 5: Ledger-B (Stripe 1 Shards 21..42 & WAL 32..64) loop enter");
    rsnano_ledger::set_ledger_b_online(true);
    kernel_common::storage::wal::set_wal_b_online(true);

    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x50);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 5 (Ledger-B) | Iters: {} | Stripe1_Batches: {}",
                iterations,
                rsnano_ledger::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed),
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;

        // 1. Highest priority: execute Stripe 1 (Shards 21..42) B-Tree mutations & WAL segments 32..64
        // in parallel with Hart 6 (Stripe 0: Shards 0..21) and Hart 7 (Stripe 2: Shards 42..64)
        // across Cluster 1's shared 2 MB L2 cache.
        hart_stage(hart_id, 0x51);
        kernel_common::watchdog::set_hart5_stage(1);
        while rsnano_ledger::try_run_ledger_b_job() {
            worked = true;
        }
        hart_stage(hart_id, 0x52);
        kernel_common::watchdog::set_hart5_stage(2);
        if kernel_common::storage::wal::try_run_wal_b_job() {
            worked = true;
        }
        hart_stage(hart_id, 0x50);

        kernel_common::watchdog::set_hart5_stage(0);
        let _ = (&node_arc, hart_id);
        kernel_common::uboot::eth_check_tx_stall();
        if worked {
            idle_spins = 1;
        } else {
            for _ in 0..idle_spins {
                if rsnano_ledger::try_run_ledger_b_job()
                    || kernel_common::storage::wal::try_run_wal_b_job()
                {
                    idle_spins = 1;
                    break;
                }
                core::hint::spin_loop();
            }
            if idle_spins < 16 {
                idle_spins <<= 1;
            }
        }
        iterations += 1;
    }
}

fn run_ledger_c_and_wal_loop(
    node_arc: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 7: Dedicated Ledger-C (Stripe 2 Shards 42..64) loop enter");
    rsnano_ledger::set_ledger_c_online(true);

    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut last_cleanup = kernel_common::clint::mtime();
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0x70);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 7 (Ledger-C) | Iters: {} | Stripe2_Batches: {}",
                iterations,
                rsnano_ledger::LEDGER_C_JOBS_COMPLETED.load(Ordering::Relaxed)
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;

        // 1. Highest priority: execute Stripe 2 (Shards 42..64) B-Tree mutations in Cluster 1's 2 MB L2
        hart_stage(hart_id, 0x71);
        while rsnano_ledger::try_run_ledger_c_job() {
            worked = true;
        }

        // 2. Periodic non-blocking NVMe Free-List & Buffer Pool excess frame reclamation
        if mtime - last_cleanup > seconds(2) {
            hart_stage(hart_id, 0x73);
            for i in 0..kernel_common::storage::SHARD_COUNT {
                if let Some(mut btree_guard) = kernel_common::storage::SHARDS[i].try_lock() {
                    if let Some(btree) = btree_guard.as_mut() {
                        btree.bpm.trim_excess();
                    }
                }
            }
            last_cleanup = mtime;
        }

        let _ = (&node_arc, &exec, hart_id);
        kernel_common::uboot::eth_check_tx_stall();
        if worked {
            idle_spins = 1;
        } else {
            for _ in 0..idle_spins {
                if rsnano_ledger::try_run_ledger_c_job() {
                    idle_spins = 1;
                    break;
                }
                core::hint::spin_loop();
            }
            if idle_spins < 16 {
                idle_spins <<= 1;
            }
        }
        iterations += 1;
    }
}

fn is_http_request_complete(req: &str) -> bool {
    let Some((headers, body)) = req.split_once("\r\n\r\n").or_else(|| req.split_once("\n\n")) else {
        return false;
    };
    if headers.starts_with("GET ") || headers.starts_with("OPTIONS ") {
        return true;
    }
    for line in headers.lines() {
        let lower = line.trim();
        if lower.len() >= 15 && lower.as_bytes()[..15].eq_ignore_ascii_case(b"content-length:") {
            if let Ok(expected_len) = lower[15..].trim().parse::<usize>() {
                return body.len() >= expected_len;
            }
        }
    }
    let trimmed = body.trim();
    !trimmed.is_empty() && trimmed.ends_with('}')
}

static RPC_ACTIVE_SINCE: [core::sync::atomic::AtomicU64; kernel_common::net::RPC_SOCKET_COUNT] =
    [const { core::sync::atomic::AtomicU64::new(0) }; kernel_common::net::RPC_SOCKET_COUNT];

fn poll_rpc_request(
    ctx: &mut kernel_common::net::NetworkContext,
) -> Option<(usize, alloc::string::String, bool)> {
    let net_cfg = kernel_common::net::get_net_config();
    if !net_cfg.rpc_enable {
        return None;
    }
    use smoltcp::socket::tcp::{Socket as SmolTcpSocket, State as SmolTcpState};
    let now = kernel_common::clint::mtime();
    for sock_idx in 0..kernel_common::net::RPC_SOCKET_COUNT {
        let socket = ctx.sockets.get_mut::<SmolTcpSocket>(ctx.rpc_handles[sock_idx]);
        match socket.state() {
            SmolTcpState::Closed => {
                RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                let _ = socket.listen(net_cfg.rpc_port);
            }
            SmolTcpState::Listen => {
                RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
            }
            SmolTcpState::TimeWait => {
                RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                socket.abort();
                let _ = socket.listen(net_cfg.rpc_port);
            }
            SmolTcpState::FinWait1
            | SmolTcpState::FinWait2
            | SmolTcpState::Closing
            | SmolTcpState::LastAck
            | SmolTcpState::CloseWait => {
                if socket.send_queue() == 0
                    && matches!(
                        socket.state(),
                        SmolTcpState::CloseWait
                            | SmolTcpState::LastAck
                            | SmolTcpState::Closing
                            | SmolTcpState::FinWait2
                    )
                {
                    RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.rpc_port);
                } else {
                    let since = RPC_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                    if since > 0 && now.wrapping_sub(since) > seconds(5) {
                        RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                        socket.abort();
                        let _ = socket.listen(net_cfg.rpc_port);
                    }
                }
            }
            SmolTcpState::SynReceived => {
                let since = RPC_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                if since == 0 {
                    RPC_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                } else if now.wrapping_sub(since) > seconds(5) {
                    RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.rpc_port);
                }
            }
            SmolTcpState::Established => {
                let since = RPC_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                if since == 0 {
                    RPC_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                } else if now.wrapping_sub(since) > seconds(5) {
                    RPC_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.rpc_port);
                    continue;
                }

                if socket.can_recv() {
                    let mut extracted: Option<alloc::string::String> = None;
                    let enable_control = net_cfg.rpc_enable_control;
                    let _ = socket.recv(|buffer| {
                        let request = core::str::from_utf8(buffer).unwrap_or("");
                        if !is_http_request_complete(request) && buffer.len() < 60_000 {
                            return (0, ());
                        }
                        extracted = Some(alloc::string::String::from(request));
                        (buffer.len(), ())
                    });
                    if let Some(req_str) = extracted {
                        return Some((sock_idx, req_str, enable_control));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn send_rpc_response(
    ctx: &mut kernel_common::net::NetworkContext,
    sock_idx: usize,
    resp_str: &str,
) {
    use smoltcp::socket::tcp::Socket as SmolTcpSocket;
    let socket = ctx.sockets.get_mut::<SmolTcpSocket>(ctx.rpc_handles[sock_idx]);
    RPC_ACTIVE_SINCE[sock_idx].store(kernel_common::clint::mtime(), Ordering::Relaxed);
    let _ = socket.send_slice(resp_str.as_bytes());
    socket.close();
}

static DASHBOARD_HTML: &[u8] = include_bytes!("dashboard.html");
static NANO_STRESS_WASM_GZ: &[u8] = include_bytes!(
    "../../tools/nano-stress/wasm/target/wasm32-unknown-unknown/release/nano_stress_wasm.wasm.gz"
);
static OPENAPI_JSON_GZ: &[u8] = include_bytes!("../../docs/openapi.json.gz");
static DASH_ACTIVE_SINCE: [core::sync::atomic::AtomicU64; kernel_common::net::DASHBOARD_SOCKET_COUNT] = [
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
];
static DASH_RX_LEN: [AtomicUsize; kernel_common::net::DASHBOARD_SOCKET_COUNT] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];
static mut DASH_RX_BUF: [[u8; 65536]; kernel_common::net::DASHBOARD_SOCKET_COUNT] =
    [[0u8; 65536]; kernel_common::net::DASHBOARD_SOCKET_COUNT];

fn find_http_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if i + 3 < buf.len()
            && buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some((i, i + 4));
        }
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, i + 2));
        }
        i += 1;
    }
    None
}

fn parse_http_content_length(headers_str: &str) -> Option<usize> {
    for line in headers_str.lines() {
        let trimmed = line.trim();
        if trimmed.len() >= 15
            && trimmed.as_bytes()[..15].eq_ignore_ascii_case(b"content-length:")
        {
            if let Ok(len) = trimmed[15..].trim().parse::<usize>() {
                return Some(len);
            }
        }
    }
    None
}

fn is_raw_http_complete(buf: &[u8]) -> Option<(usize, usize)> {
    let (hdr_end, body_start) = find_http_header_end(buf)?;
    let headers_str = core::str::from_utf8(&buf[..hdr_end]).ok()?;
    if headers_str.starts_with("GET ") || headers_str.starts_with("OPTIONS ") {
        return Some((hdr_end, body_start));
    }
    if let Some(expected_len) = parse_http_content_length(headers_str) {
        if buf.len().saturating_sub(body_start) >= expected_len {
            return Some((hdr_end, body_start));
        }
        return None;
    }
    let body = &buf[body_start..];
    if !body.is_empty() && body.ends_with(b"}") {
        return Some((hdr_end, body_start));
    }
    None
}

fn format_dashboard_metrics_json(node: &Arc<Node>) -> String {
    let now = kernel_common::clint::mtime();
    let boot = BOOT_MTIME.load(Ordering::Relaxed);
    let uptime_sec = if boot > 0 && now >= boot {
        (now - boot) / CLINT_FREQ
    } else {
        now / CLINT_FREQ
    };

    let blocks_stored = node.ledger.block_count();
    let blocks_pruned = node.ledger.pruned_count();
    let blocks_full = blocks_stored.saturating_sub(blocks_pruned);
    let blocks_confirmed = node.ledger.confirmed_count();
    let unchecked = node.unchecked.len();
    let bpq_len = node.block_processor.try_total_queue_len().unwrap_or(0);
    let confirming_set_len = node.confirming_set.try_len().unwrap_or(0);
    let active_elections = node.active.try_read().map(|a| a.len()).unwrap_or(0);

    let bp = &rsnano_node::block_processing::BLOCK_PROF;
    let bp_ms = |i: usize| (bp[i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    let bp_n = |i: usize| bp[i].load(Ordering::Relaxed) as usize;

    let ws = &kernel_common::storage::wal::WAL_STATS;
    let wal_ckpts = ws[0].load(Ordering::Relaxed);
    let wal_pages = ws[1].load(Ordering::Relaxed);
    let wal_applied = ws[2].load(Ordering::Relaxed);
    let wal_ms = (ws[3].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;

    let h1_ms = |i: usize| (HART1_PROF[i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    let tick_ms = |c: &core::sync::atomic::AtomicU64| (c.load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    let io = &kernel_common::uboot::DEV_IO_PROF;
    let io_n = |i: usize| io[i].load(Ordering::Relaxed);
    let io_ms = |i: usize| tick_ms(&io[i]);
    let sp = &kernel_common::storage::bpm::STORAGE_PROF;
    let sp_n = |i: usize| sp[i].load(Ordering::Relaxed);
    let sp_ms = |i: usize| tick_ms(&sp[i]);
    let hart_arr = |arr: &[core::sync::atomic::AtomicU64; 16], as_ms: bool| {
        let mut out = alloc::string::String::from("[");
        for i in 0..16 {
            if i > 0 {
                out.push(',');
            }
            let val = if as_ms {
                tick_ms(&arr[i]) as u64
            } else {
                arr[i].load(Ordering::Relaxed)
            };
            out.push_str(&alloc::format!("{}", val));
        }
        out.push(']');
        out
    };
    let miss_n_hart = hart_arr(&kernel_common::storage::bpm::MISS_N_HART, false);
    let miss_ms_hart = hart_arr(&kernel_common::storage::bpm::MISS_TICKS_HART, true);
    let shard_hold_ms_hart = hart_arr(&kernel_common::storage::LOCK_HOLD, true);
    let crypto_sig_ms_hart = hart_arr(&CRYPTO_SIG_TICKS, true);
    let crypto_sig_n_hart = hart_arr(&CRYPTO_SIG_N, false);
    let crypto_vote_ms_hart = hart_arr(&CRYPTO_VOTE_TICKS, true);
    let crypto_msg_ms_hart = hart_arr(&CRYPTO_MSG_TICKS, true);
    let mp = &rsnano_node::transport::MSG_PROF;
    let mp_n = |i: usize| mp[i].load(Ordering::Relaxed);
    let mp_ms = |i: usize| (mp[7 + i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as u64;
    let msgprof_n = alloc::format!(
        "[{},{},{},{},{},{},{}]",
        mp_n(0), mp_n(1), mp_n(2), mp_n(3), mp_n(4), mp_n(5), mp_n(6)
    );
    let msgprof_ms = alloc::format!(
        "[{},{},{},{},{},{},{}]",
        mp_ms(0), mp_ms(1), mp_ms(2), mp_ms(3), mp_ms(4), mp_ms(5), mp_ms(6)
    );
    let recount_json = match rsnano_ledger::LEDGER_RECOUNT.try_lock() {
        Some(rc) => {
            let end = if rc.done { rc.end_tick } else { kernel_common::clint::mtime() };
            let elapsed_ms = if rc.started { (end.saturating_sub(rc.start_tick)) * 1000 / CLINT_FREQ } else { 0 };
            let mut top = alloc::string::String::from("[");
            for k in 0..rc.top_len {
                let e = &rc.top[k];
                if k > 0 {
                    top.push(',');
                }
                top.push_str(&alloc::format!(
                    "{{\"account\":\"{}\",\"block_count\":{},\"conf_height\":{},\"gap\":{}}}",
                    e.account.encode_account(),
                    e.block_count,
                    e.conf_height,
                    e.gap()
                ));
            }
            top.push(']');
            let acc_list = |arr: &[rsnano_core::Account]| {
                let mut out = alloc::string::String::from("[");
                for (k, a) in arr.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    out.push_str(&a.encode_account());
                    out.push('"');
                }
                out.push(']');
                out
            };
            let orphan_samples = acc_list(&rc.orphan_samples[..rc.orphan_samples_len]);
            let missing_conf_samples = acc_list(&rc.missing_conf_samples[..rc.missing_conf_samples_len]);
            let mut orphan_hist = alloc::string::String::from("[");
            for (k, v) in rc.orphan_hist.iter().enumerate() {
                if k > 0 {
                    orphan_hist.push(',');
                }
                orphan_hist.push_str(&alloc::format!("{}", v));
            }
            orphan_hist.push(']');
            alloc::format!(
                "{{\"auto_repair\":{},\"started\":{},\"done\":{},\"elapsed_ms\":{},\"accounts\":{},\"sum_block_count\":{},\"conf_entries\":{},\"sum_conf_height\":{},\"unconfirmed_accounts\":{},\"unconfirmed_blocks\":{},\"missing_conf_accounts\":{},\"missing_conf_blocks\":{},\"conf_over_accounts\":{},\"conf_over_blocks\":{},\"orphan_conf_entries\":{},\"orphan_conf_height\":{},\"cached_start\":{{\"blocks\":{},\"confirmed\":{},\"accounts\":{}}},\"cached_end\":{{\"blocks\":{},\"confirmed\":{},\"accounts\":{}}},\"top_gaps\":{},\"orphan_samples\":{},\"missing_conf_samples\":{},\"orphan_hist\":{},\"repair\":{},\"repaired_accounts\":{},\"repaired_blocks\":{},\"removed_blocks\":{},\"repaired_missing_conf_accounts\":{},\"repaired_missing_conf_blocks\":{},\"removed_orphan_conf_entries\":{},\"removed_orphan_conf_height\":{},\"bootstrap_seeded\":{},\"repair_failed\":{},\"repaired_rep_weights\":{},\"counters_applied\":{},\"applied\":{{\"blocks\":{},\"confirmed\":{},\"accounts\":{}}}}}",
                node.config.enable_auto_repair,
                rc.started,
                rc.done,
                elapsed_ms,
                rc.accounts,
                rc.sum_block_count,
                rc.conf_entries,
                rc.sum_conf_height,
                rc.unconfirmed_accounts,
                rc.unconfirmed_blocks,
                rc.missing_conf_accounts,
                rc.missing_conf_blocks,
                rc.conf_over_accounts,
                rc.conf_over_blocks,
                rc.orphan_conf_entries,
                rc.orphan_conf_height,
                rc.start_block_count,
                rc.start_confirmed_count,
                rc.start_account_count,
                rc.end_block_count,
                rc.end_confirmed_count,
                rc.end_account_count,
                top,
                orphan_samples,
                missing_conf_samples,
                orphan_hist,
                rc.repair,
                rc.repaired_accounts,
                rc.repaired_blocks,
                rc.removed_blocks,
                rc.repaired_missing_conf_accounts,
                rc.repaired_missing_conf_blocks,
                rc.removed_orphan_conf_entries,
                rc.removed_orphan_conf_height,
                rc.bootstrap_seeded,
                rc.repair_failed,
                rc.repaired_rep_weights,
                rc.counters_applied,
                rc.applied_block_count,
                rc.applied_confirmed_count,
                rc.applied_account_count
            )
        }
        None => alloc::string::String::from("null"),
    };

    // Read-only bootstrap root-blocker diagnostics. The bootstrapper holds this lock almost
    // continuously during frontier scans, so retry `try_lock` a bounded number of times
    // (never blocks indefinitely; falls back to `null`).
    let bootstrap_blockers_json = {
        let state_arc = node.bootstrapper.get_state();
        let mut guard = None;
        for _ in 0..200_000 {
            if let Some(g) = state_arc.try_lock() {
                guard = Some(g);
                break;
            }
            core::hint::spin_loop();
        }
        match guard {
            Some(state) => {
                let ca = &state.candidate_accounts;
                let mut out = alloc::format!(
                    "{{\"blocking\":{},\"blocking_unknown\":{},\"priorities\":{},\"top\":[",
                    ca.blocked_len(),
                    ca.blocking_unknown_len(),
                    ca.priority_len()
                );
                for (k, b) in ca.top_blockers(8).iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    let opt_acc = |a: Option<rsnano_core::Account>| match a {
                        Some(a) => alloc::format!("\"{}\"", a.encode_account()),
                        None => alloc::string::String::from("null"),
                    };
                    out.push_str(&alloc::format!(
                        "{{\"account\":\"{}\",\"waiters\":{},\"prioritized\":{},\"blocked\":{},\"dead\":{},\"own_dependency\":\"{}\",\"own_dependency_account\":\"{}\",\"root\":{},\"cycle\":{}}}",
                        b.account.encode_account(),
                        b.waiters,
                        b.prioritized,
                        b.blocked,
                        b.dead,
                        b.own_dependency,
                        b.own_dependency_account.encode_account(),
                        opt_acc(b.root),
                        opt_acc(b.cycle)
                    ));
                }
                out.push_str("],\"priorities_list\":[");
                for (k, (acc, prio, fails, safe, gap)) in ca.priority_snapshot(16).iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push_str(&alloc::format!(
                        "{{\"account\":\"{}\",\"priority\":{:.3},\"fails\":{},\"safe\":{},\"gap_target\":{}}}",
                        acc.encode_account(),
                        prio,
                        fails,
                        safe,
                        match gap {
                            Some(h) => alloc::format!("\"{}\"", h),
                            None => alloc::string::String::from("null"),
                        }
                    ));
                }
                out.push_str("],\"block_failures\":[");
                for (k, (acc, dep, reason)) in ca.recent_block_failures().iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push_str(&alloc::format!(
                        "{{\"account\":\"{}\",\"dependency\":\"{}\",\"reason\":{}}}",
                        acc.encode_account(),
                        dep,
                        reason
                    ));
                }
                let (dead_deps, dead_accs) = ca.dead_marker_counts();
                out.push_str(&alloc::format!(
                    "],\"dead_dependencies\":{},\"dead_accounts\":{}",
                    dead_deps, dead_accs
                ));
                out.push_str(",\"unknown\":[");
                for (k, (acc, dep)) in ca.unknown_blockers(8).iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push_str(&alloc::format!(
                        "{{\"account\":\"{}\",\"dependency\":\"{}\"}}",
                        acc.encode_account(),
                        dep
                    ));
                }
                out.push_str("]}");
                out
            }
            None => alloc::string::String::from("null"),
        }
    };
    // Read-only pull-reply trace for dependency ("root") accounts.
    let root_trace_json = {
        let mut out = alloc::string::String::from("{\"replies\":[");
        for (k, r) in rsnano_node::bootstrap::reply_diag::replies().iter().enumerate() {
            if k > 0 {
                out.push(',');
            }
            out.push_str(&alloc::format!(
                "{{\"account\":\"{}\",\"type\":{},\"start\":\"{}\",\"req\":{},\"len\":{},\"verify\":{},\"first\":\"{}\",\"first_prev\":\"{}\",\"first_account\":\"{}\",\"first_exists\":{},\"submitted\":{}}}",
                r.account.encode_account(),
                r.query_type,
                r.start,
                r.requested,
                r.resp_len,
                r.verify,
                r.first_hash,
                r.first_prev,
                r.first_account.encode_account(),
                r.first_exists,
                if r.submitted == 0xFFFF { -1i32 } else { r.submitted as i32 }
            ));
        }
        out.push_str("],\"outcomes\":[");
        for (k, o) in rsnano_node::bootstrap::reply_diag::outcomes().iter().enumerate() {
            if k > 0 {
                out.push(',');
            }
            out.push_str(&alloc::format!(
                "{{\"account\":\"{}\",\"hash\":\"{}\",\"result\":{}}}",
                o.account.encode_account(),
                o.hash,
                o.result
            ));
        }
        out.push_str("]}");
        out
    };

    let net_cfg = kernel_common::net::get_net_config();
    let mut h0_task_buf = [0u8; 24];
    let h0_task = kernel_common::watchdog::hart0_task_name(&mut h0_task_buf);
    let mut panic_buf = [0u8; 48];
    let panic_str = match kernel_common::watchdog::panic_info(&mut panic_buf) {
        Some((h, f, l)) => alloc::format!("hart={} {}:{}", h, f, l),
        None => alloc::string::String::new(),
    };
    let trap_str = match kernel_common::watchdog::trap_info() {
        Some((h, sc, epc, tv)) => alloc::format!("hart={} scause={:#x} sepc={:#x} stval={:#x}", h, sc, epc, tv),
        None => alloc::string::String::new(),
    };
    let body = alloc::format!(
        "{{\"network\":\"{}\",\"dashboard_wallet_enabled\":{},\"dashboard_pos_enable\":{},\"uptime_sec\":{},\"unix_time_sec\":{},\"h0_age_ms\":{},\"h6_age_ms\":{},\"h0_stage\":{},\"h0_task\":\"{}\",\"h5_stage\":{},\"h6_stage\":{},\"fatal_stall\":{},\"panic_info\":\"{}\",\"trap_info\":\"{}\",\"blocks_stored\":{},\"blocks_full\":{},\"blocks_pruned\":{},\"blocks_confirmed\":{},\"unchecked\":{},\"bpq_len\":{},\"confirming_set_len\":{},\"active_elections\":{},\"bps\":{},\"cps\":{},\"peers_total\":{},\"peers_outbound\":{},\"online_stake_nano\":{},\"heap_used_mb\":{},\"heap_free_mb\":{},\"slab_cached_mb\":{},\"db_kb\":{},\"db_cache_mb\":{},\"db_free_pages\":{},\"wal_checkpoints\":{},\"wal_pages\":{},\"wal_applied_pages\":{},\"wal_ckpt_ms\":{},\"prof_sig_ms\":{},\"prof_ledger_ms\":{},\"prof_post_ms\":{},\"prof_batches\":{},\"prof_blocks\":{},\"prof_verified\":{},\"hart1_net_ms\":{},\"hart1_msgproc_ms\":{},\"hart1_sig_ms\":{},\"hart1_exec_ms\":{},\"msgprof_n\":{},\"msgprof_ms\":{},\"io_read_n\":{},\"io_read_sectors\":{},\"io_read_wait_ms\":{},\"io_read_dev_ms\":{},\"io_write_n\":{},\"io_write_sectors\":{},\"io_write_wait_ms\":{},\"io_write_dev_ms\":{},\"bpm_miss_n\":{},\"bpm_miss_ms\":{},\"shard_wait_ms_h5\":{},\"shard_hold_ms_h5\":{},\"shard_wait_ms_h6\":{},\"shard_hold_ms_h6\":{},\"shard_wait_ms_h7\":{},\"shard_hold_ms_h7\":{},\"stripe1_batches\":{},\"stripe2_batches\":{},\"lprof_create_validator_ms\":{},\"lprof_loop1_ms\":{},\"lprof_loop2_ms\":{},\"lprof_inserter_ms\":{},\"lprof_validate_ms\":{},\"lprof_insert_ms\":{},\"miss_n_hart\":{},\"miss_ms_hart\":{},\"shard_hold_ms_hart\":{},\"prof_prescan_ms\":{},\"prof_sigwait_ms\":{},\"prof_sighelp_ms\":{},\"prof_sigwait_blocks\":{},\"prof_post_build_ms\":{},\"prof_post_send_ms\":{},\"prof_post_unchecked_ms\":{},\"prof_post_tail_ms\":{},\"crypto_sig_ms_hart\":{},\"crypto_sig_n_hart\":{},\"crypto_vote_ms_hart\":{},\"crypto_msg_ms_hart\":{},\"verify16_calls\":{},\"verify16_lanes\":{},\"verify4_calls\":{},\"verify_scalar_n\":{},\"verify16_enabled\":{},\"hart_mhz\":{},\"insert_prof_ms\":{},\"insert_steals\":{},\"vlog_kb\":{},\"vlog_records\":{},\"vlog_ring_hits\":{},\"vlog_nvme_reads\":{},\"io_flush_n\":{},\"io_flush_ms\":{},\"recount\":{},\"bootstrap_blockers\":{},\"root_trace\":{}}}",
        node.network_params.network.current_network.as_str(),
        net_cfg.dashboard_wallet_enabled,
        net_cfg.dashboard_pos_enable,
        uptime_sec,
        rsnano_core::utils::UnixTimestamp::now().as_u64(),
        kernel_common::watchdog::hart0_age_ms(),
        kernel_common::watchdog::hart6_age_ms(),
        kernel_common::watchdog::hart0_stage(),
        h0_task,
        kernel_common::watchdog::hart5_stage(),
        kernel_common::watchdog::hart6_stage(),
        kernel_common::watchdog::is_fatal_stall(),
        panic_str,
        trap_str,
        blocks_stored,
        blocks_full,
        blocks_pruned,
        blocks_confirmed,
        unchecked,
        bpq_len,
        confirming_set_len,
        active_elections,
        MON_BPS.load(Ordering::Relaxed),
        MON_CPS.load(Ordering::Relaxed),
        MON_PEERS_TOTAL.load(Ordering::Relaxed),
        MON_PEERS_OUT.load(Ordering::Relaxed),
        MON_STAKE_NANO.load(Ordering::Relaxed),
        MON_HEAP_USED_MB.load(Ordering::Relaxed),
        MON_HEAP_FREE_MB.load(Ordering::Relaxed),
        MON_SLAB_MB.load(Ordering::Relaxed),
        MON_DB_KB.load(Ordering::Relaxed),
        MON_CACHE_MB.load(Ordering::Relaxed),
        DB_PAGES_FREE.load(Ordering::Relaxed),
        wal_ckpts,
        wal_pages,
        wal_applied,
        wal_ms,
        bp_ms(0),
        bp_ms(1),
        bp_ms(2),
        bp_n(3),
        bp_n(4),
        bp_n(5),
        h1_ms(0),
        h1_ms(1),
        h1_ms(2),
        h1_ms(3),
        msgprof_n,
        msgprof_ms,
        io_n(0),
        io_n(1),
        io_ms(2),
        io_ms(3),
        io_n(4),
        io_n(5),
        io_ms(6),
        io_ms(7),
        sp_n(0),
        sp_ms(1),
        tick_ms(&kernel_common::storage::LOCK_WAIT[5]),
        tick_ms(&kernel_common::storage::LOCK_HOLD[5]),
        tick_ms(&kernel_common::storage::LOCK_WAIT[6]),
        tick_ms(&kernel_common::storage::LOCK_HOLD[6]),
        tick_ms(&kernel_common::storage::LOCK_WAIT[7]),
        tick_ms(&kernel_common::storage::LOCK_HOLD[7]),
        rsnano_ledger::LEDGER_B_JOBS_COMPLETED.load(Ordering::Relaxed),
        rsnano_ledger::LEDGER_C_JOBS_COMPLETED.load(Ordering::Relaxed),
        tick_ms(&rsnano_ledger::LEDGER_PROF[0]),
        tick_ms(&rsnano_ledger::LEDGER_PROF[3]),
        tick_ms(&rsnano_ledger::LEDGER_PROF[4]),
        tick_ms(&rsnano_ledger::LEDGER_PROF[5]),
        tick_ms(&rsnano_ledger::LEDGER_PROF[1]),
        tick_ms(&rsnano_ledger::LEDGER_PROF[2]),
        miss_n_hart,
        miss_ms_hart,
        shard_hold_ms_hart,
        bp_ms(8),
        bp_ms(9),
        bp_ms(10),
        bp_n(11),
        bp_ms(12),
        bp_ms(6),
        bp_ms(7),
        bp_ms(13),
        crypto_sig_ms_hart,
        crypto_sig_n_hart,
        crypto_vote_ms_hart,
        crypto_msg_ms_hart,
        rsnano_node::signatures::VERIFY_PROF[0].load(Ordering::Relaxed),
        rsnano_node::signatures::VERIFY_PROF[1].load(Ordering::Relaxed),
        rsnano_node::signatures::VERIFY_PROF[2].load(Ordering::Relaxed),
        rsnano_node::signatures::VERIFY_PROF[3].load(Ordering::Relaxed),
        rsnano_node::signatures::USE_VERIFY16.load(Ordering::Relaxed),
        hart_arr(&HART_MHZ, false),
        {
            let ip = &rsnano_ledger::INSERT_PROF;
            let mut out = alloc::string::String::from("[");
            for i in 0..12 {
                if i > 0 {
                    out.push(',');
                }
                let v = ip[i].load(Ordering::Relaxed);
                let v = if i == 6 { v } else { v * 1000 / CLINT_FREQ };
                out.push_str(&alloc::format!("{}", v));
            }
            out.push(']');
            out
        },
        rsnano_ledger::INSERT_PROF[6].load(Ordering::Relaxed),
        kernel_common::storage::vlog::current_positions().iter().sum::<u64>() / 1024,
        kernel_common::storage::vlog::VLOG_STATS[0].load(Ordering::Relaxed),
        kernel_common::storage::vlog::VLOG_STATS[2].load(Ordering::Relaxed),
        kernel_common::storage::vlog::VLOG_STATS[3].load(Ordering::Relaxed),
        kernel_common::nvme::NVME_FLUSH_PROF[0].load(Ordering::Relaxed),
        tick_ms(&kernel_common::nvme::NVME_FLUSH_PROF[1]),
        recount_json,
        bootstrap_blockers_json,
        root_trace_json,
    );

    alloc::format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn handle_dashboard_stress_batch(
    node: &Arc<Node>,
    request_line: &str,
    body: &[u8],
) -> String {
    if !node.network_params.network.is_dev_network() {
        let err = "{\"error\":\"Stress test is only enabled on the dev network\"}";
        return alloc::format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err.len(),
            err
        );
    }
    let zero_pow = request_line.contains("zero_pow=1");
    let autoconfirm = request_line.contains("autoconfirm=1");

    let count = body.len() / 216;
    let mut blocks = alloc::vec::Vec::with_capacity(count);
    for i in 0..count {
        let slice = &body[i * 216..(i + 1) * 216];
        let mut reader = rsnano_core::utils::BufferReader::new(slice);
        if let Ok(sb) = rsnano_core::StateBlock::deserialize(&mut reader) {
            blocks.push(rsnano_core::Block::State(sb));
        }
    }

    let t0 = kernel_common::clint::mtime();
    let n = blocks.len();
    let mut valid_flags = alloc::vec![true; n];
    if zero_pow {
        for b in &blocks {
            b.set_pow_base_verified(true);
        }
    } else {
        let mut i = 0;
        while i + 4 <= n {
            let group = [&blocks[i], &blocks[i + 1], &blocks[i + 2], &blocks[i + 3]];
            let res = node.network_params.work.validate_entry_blocks_4(group);
            valid_flags[i] = res[0];
            valid_flags[i + 1] = res[1];
            valid_flags[i + 2] = res[2];
            valid_flags[i + 3] = res[3];
            i += 4;
        }
        while i < n {
            valid_flags[i] = node.network_params.work.validate_entry_block(&blocks[i]);
            i += 1;
        }
    }
    let t1 = kernel_common::clint::mtime();

    let mut accepted = 0usize;
    let mut rejected_pow = 0usize;
    let mut queue_full = 0usize;
    let mut vote_hashes = alloc::vec::Vec::new();

    for (block, pow_ok) in blocks.into_iter().zip(valid_flags.into_iter()) {
        if !pow_ok {
            rejected_pow += 1;
            continue;
        }
        let hash = block.hash();
        let ctx = rsnano_node::block_processing::BlockContext::new(
            block,
            rsnano_node::block_processing::BlockSource::LiveOriginator,
            rsnano_network::ChannelId::LOOPBACK,
        );
        if node.block_processor_queue.push(ctx) {
            accepted += 1;
            if autoconfirm && vote_hashes.len() < 255 {
                vote_hashes.push(hash);
            }
        } else {
            queue_full += 1;
        }
    }

    if autoconfirm && !vote_hashes.is_empty() {
        let vote = Arc::new(rsnano_core::Vote::new_final(
            &rsnano_core::DEV_GENESIS_KEY,
            vote_hashes,
        ));
        let _ = node.vote_processor_queue.enqueue(
            vote,
            None,
            rsnano_core::VoteSource::Live,
            None,
        );
    }
    let t2 = kernel_common::clint::mtime();

    let ticks_per_us = (CLINT_FREQ / 1_000_000).max(1);
    let pow_us = (t1.wrapping_sub(t0)) / ticks_per_us;
    let enq_us = (t2.wrapping_sub(t1)) / ticks_per_us;
    let bpq_len = node.block_processor.total_queue_len();

    let resp_body = alloc::format!(
        "{{\"accepted\":{},\"rejected_pow\":{},\"queue_full\":{},\"pow_us\":{},\"enq_us\":{},\"bpq_len\":{}}}",
        accepted,
        rejected_pow,
        queue_full,
        pow_us,
        enq_us,
        bpq_len
    );
    alloc::format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    )
}

enum PendingDashboardReq {
    Metrics {
        sock_idx: usize,
    },
    StressBatch {
        sock_idx: usize,
        first_line: alloc::string::String,
        body: alloc::vec::Vec<u8>,
    },
    Rpc {
        sock_idx: usize,
        req_str: alloc::string::String,
    },
}

fn send_dashboard_response(
    ctx: &mut kernel_common::net::NetworkContext,
    sock_idx: usize,
    resp: &[u8],
) {
    use smoltcp::socket::tcp::{Socket as SmolTcpSocket, State as SmolTcpState};
    let socket = ctx
        .sockets
        .get_mut::<SmolTcpSocket>(ctx.dashboard_handles[sock_idx]);
    if socket.state() == SmolTcpState::Established {
        let _ = socket.send_slice(resp);
        socket.close();
    }
    DASH_ACTIVE_SINCE[sock_idx].store(kernel_common::clint::mtime(), Ordering::Relaxed);
}

fn handle_dashboard_server(
    ctx: &mut kernel_common::net::NetworkContext,
) -> Option<PendingDashboardReq> {
    let net_cfg = kernel_common::net::get_net_config();
    if !net_cfg.dashboard_enable {
        return None;
    }
    use smoltcp::socket::tcp::{Socket as SmolTcpSocket, State as SmolTcpState};
    let now = kernel_common::clint::mtime();

    for sock_idx in 0..kernel_common::net::DASHBOARD_SOCKET_COUNT {
        let socket = ctx.sockets.get_mut::<SmolTcpSocket>(ctx.dashboard_handles[sock_idx]);
        match socket.state() {
            SmolTcpState::Closed => {
                DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                let _ = socket.listen(net_cfg.dashboard_port);
            }
            SmolTcpState::Listen => {
                DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
            }
            SmolTcpState::TimeWait => {
                DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                socket.abort();
                let _ = socket.listen(net_cfg.dashboard_port);
            }
            SmolTcpState::FinWait1
            | SmolTcpState::FinWait2
            | SmolTcpState::Closing
            | SmolTcpState::LastAck
            | SmolTcpState::CloseWait => {
                if socket.send_queue() == 0
                    && matches!(
                        socket.state(),
                        SmolTcpState::CloseWait
                            | SmolTcpState::LastAck
                            | SmolTcpState::Closing
                            | SmolTcpState::FinWait2
                    )
                {
                    DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.dashboard_port);
                } else {
                    let since = DASH_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                    if since > 0 && now.wrapping_sub(since) > seconds(8) {
                        DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                        DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                        socket.abort();
                        let _ = socket.listen(net_cfg.dashboard_port);
                    }
                }
            }
            SmolTcpState::SynReceived => {
                let since = DASH_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                if since == 0 {
                    DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                } else if now.wrapping_sub(since) > seconds(5) {
                    DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.dashboard_port);
                }
            }
            SmolTcpState::Established => {
                let since = DASH_ACTIVE_SINCE[sock_idx].load(Ordering::Relaxed);
                if since == 0 {
                    DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                } else if now.wrapping_sub(since) > seconds(8) {
                    DASH_ACTIVE_SINCE[sock_idx].store(0, Ordering::Relaxed);
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    socket.abort();
                    let _ = socket.listen(net_cfg.dashboard_port);
                    continue;
                }

                if socket.can_recv() {
                    // Drain incoming TCP segments into contiguous static buffer `DASH_RX_BUF[sock_idx]`
                    // so multi-segment POST bodies (up to 64 KB) never wrap around smoltcp's ring buffer.
                    // SAFETY: Only Hart 1 accesses `DASH_RX_BUF` inside `handle_dashboard_server`.
                    let mut rx_len = DASH_RX_LEN[sock_idx].load(Ordering::Relaxed);
                    unsafe {
                        let buf_ptr = core::ptr::addr_of_mut!(DASH_RX_BUF[sock_idx]) as *mut u8;
                        if rx_len < 65536 {
                            let dst =
                                core::slice::from_raw_parts_mut(buf_ptr.add(rx_len), 65536 - rx_len);
                            if let Ok(read_n) = socket.recv_slice(dst) {
                                rx_len += read_n;
                                DASH_RX_LEN[sock_idx].store(rx_len, Ordering::Relaxed);
                            }
                        }
                    }
                }

                let rx_len = DASH_RX_LEN[sock_idx].load(Ordering::Relaxed);
                if rx_len == 0 {
                    continue;
                }
                // SAFETY: Only Hart 1 reads `DASH_RX_BUF[sock_idx]`.
                let req_slice = unsafe {
                    let buf_ptr = core::ptr::addr_of!(DASH_RX_BUF[sock_idx]) as *const u8;
                    core::slice::from_raw_parts(buf_ptr, rx_len)
                };
                let complete_opt = is_raw_http_complete(req_slice);
                let Some((hdr_end, body_start)) = complete_opt else {
                    if rx_len < 65000 {
                        continue;
                    }
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    let _ = socket
                        .send_slice(b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\n\r\n");
                    socket.close();
                    continue;
                };

                let headers_str = core::str::from_utf8(&req_slice[..hdr_end]).unwrap_or("");
                let first_line = headers_str.lines().next().unwrap_or("");
                let content_len =
                    parse_http_content_length(headers_str).unwrap_or(rx_len.saturating_sub(body_start));
                let body_end = (body_start + content_len).min(rx_len);
                let body_bytes = &req_slice[body_start..body_end];

                if first_line.starts_with("OPTIONS ") {
                    let _ = socket.send_slice(
                        b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Accept, Origin, Authorization, X-Requested-With\r\nAccess-Control-Max-Age: 86400\r\nConnection: close\r\n\r\n",
                    );
                } else if first_line.starts_with("GET /favicon.ico") {
                    let _ = socket.send_slice(
                        b"HTTP/1.1 204 No Content\r\nCache-Control: max-age=86400\r\nConnection: close\r\n\r\n",
                    );
                } else if first_line.starts_with("GET / ") || first_line.starts_with("GET /index.html") {
                    let hdr = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                        DASHBOARD_HTML.len()
                    );
                    let _ = socket.send_slice(hdr.as_bytes());
                    let _ = socket.send_slice(DASHBOARD_HTML);
                } else if first_line.starts_with("GET /nano_stress.wasm") {
                    let hdr = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/wasm\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
                        NANO_STRESS_WASM_GZ.len()
                    );
                    let _ = socket.send_slice(hdr.as_bytes());
                    let _ = socket.send_slice(NANO_STRESS_WASM_GZ);
                } else if first_line.starts_with("GET /openapi.json") {
                    let hdr = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
                        OPENAPI_JSON_GZ.len()
                    );
                    let _ = socket.send_slice(hdr.as_bytes());
                    let _ = socket.send_slice(OPENAPI_JSON_GZ);
                } else if first_line.starts_with("GET /api/recount_repair") {
                    // Re-arms the recount in structural + counter repair mode.
                    let accepted = if let Some(mut rc) = rsnano_ledger::LEDGER_RECOUNT.try_lock() {
                        if rc.is_running() {
                            false
                        } else {
                            rc.started = false;
                            rc.done = false;
                            rc.repair_requested = true;
                            rc.read_only_requested = false;
                            true
                        }
                    } else {
                        false
                    };
                    let body = if accepted { "{\"recount\":\"repair_scheduled\"}" } else { "{\"recount\":\"busy\"}" };
                    let resp = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.send_slice(resp.as_bytes());
                } else if first_line.starts_with("GET /api/recount_start") {
                    // Re-arms the read-only ledger recount; Hart 4 restarts it on its next step.
                    let accepted = if let Some(mut rc) = rsnano_ledger::LEDGER_RECOUNT.try_lock() {
                        if rc.is_running() {
                            false
                        } else {
                            rc.started = false;
                            rc.done = false;
                            rc.repair_requested = false;
                            rc.read_only_requested = true;
                            true
                        }
                    } else {
                        false
                    };
                    let body = if accepted { "{\"recount\":\"restarting\"}" } else { "{\"recount\":\"busy\"}" };
                    let resp = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.send_slice(resp.as_bytes());
                } else if first_line.starts_with("GET /api/verify16") {
                    // A/B switch for the A100 16-lane Ed25519 path (diagnostics only; both paths
                    // have identical verification semantics).
                    if first_line.contains("on=0") {
                        rsnano_node::signatures::USE_VERIFY16.store(false, Ordering::Relaxed);
                    } else if first_line.contains("on=1") {
                        rsnano_node::signatures::USE_VERIFY16.store(true, Ordering::Relaxed);
                    }
                    let body = alloc::format!(
                        "{{\"verify16_enabled\":{}}}",
                        rsnano_node::signatures::USE_VERIFY16.load(Ordering::Relaxed)
                    );
                    let resp = alloc::format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.send_slice(resp.as_bytes());
                } else if first_line.starts_with("GET /api/metrics") {
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                    return Some(PendingDashboardReq::Metrics { sock_idx });
                } else if first_line.starts_with("POST /api/stress_batch") {
                    let first_line_owned = alloc::string::String::from(first_line);
                    let body_owned = body_bytes.to_vec();
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                    return Some(PendingDashboardReq::StressBatch {
                        sock_idx,
                        first_line: first_line_owned,
                        body: body_owned,
                    });
                } else if first_line.starts_with("POST /api/rpc") || first_line.starts_with("POST / ") {
                    let req_owned =
                        alloc::string::String::from(core::str::from_utf8(req_slice).unwrap_or(""));
                    DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                    DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                    return Some(PendingDashboardReq::Rpc {
                        sock_idx,
                        req_str: req_owned,
                    });
                } else {
                    let _ = socket.send_slice(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
                }

                DASH_RX_LEN[sock_idx].store(0, Ordering::Relaxed);
                DASH_ACTIVE_SINCE[sock_idx].store(now, Ordering::Relaxed);
                socket.close();
            }
            _ => {}
        }
    }
    None
}

struct BareMetalDnsResolver;
impl rsnano_network::AsyncDnsResolver for BareMetalDnsResolver {
    fn resolve(
        &self,
        host: &str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<alloc::vec::Vec<core::net::IpAddr>>> + Send>>
    {
        if let Ok(ip) = core::net::IpAddr::from_str(host) {
            return Box::pin(async move { Ok(alloc::vec![ip]) });
        }
        let host_owned = String::from(host);
        Box::pin(async move {
            match kernel_common::net::resolve(&host_owned).await {
                Ok(addrs) => {
                    let mut ips = alloc::vec::Vec::new();
                    for addr in addrs {
                        match addr {
                            smoltcp::wire::IpAddress::Ipv4(a) => {
                                let b: [u8; 4] = unsafe { core::mem::transmute(a) };
                                ips.push(core::net::IpAddr::V4(core::net::Ipv4Addr::new(
                                    b[0], b[1], b[2], b[3],
                                )));
                            }
                            smoltcp::wire::IpAddress::Ipv6(a) => {
                                let b: [u8; 16] = unsafe { core::mem::transmute(a) };
                                ips.push(core::net::IpAddr::V6(core::net::Ipv6Addr::from(b)));
                            }
                        }
                    }
                    Ok(ips)
                }
                Err(_) => Err(anyhow::anyhow!("DNS resolution failed")),
            }
        })
    }
}

fn run_hdmi_display_and_monitor_loop(
    node_mon: Arc<Node>,
    exec: kernel_common::async_rt::Executor,
    hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 15: Waveshare HDMI SimpleFB Dashboard & System Monitor loop enter");
    let mut last_tick = kernel_common::clint::mtime();
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut last_hdmi = kernel_common::clint::mtime();
    let mut last_stall_print = kernel_common::clint::mtime();
    let mut last_stored_count = node_mon.ledger.block_count();
    let mut last_confirmed_count = node_mon.ledger.confirmed_count();
    let mut last_hdmi_stored = last_stored_count;
    let mut shard_pages = [0usize; kernel_common::storage::SHARD_COUNT];
    let mut shard_free = [0usize; kernel_common::storage::SHARD_COUNT];
    let mut shard_cached = [0usize; kernel_common::storage::SHARD_COUNT];
    {
        let shard_max = kernel_common::storage::SHARD_SIZE_PAGES.load(Ordering::Relaxed);
        for i in 0..kernel_common::storage::SHARD_COUNT {
            if let Some(mut btree_guard) = kernel_common::storage::SHARDS[i].try_lock() {
                if let Some(btree) = btree_guard.as_mut() {
                    shard_pages[i] = btree.page_count();
                    shard_free[i] = btree.capacity_remaining(shard_max) + btree.free_page_count();
                    shard_cached[i] = btree.bpm.cached_page_count();
                }
            }
        }
    }
    let mut cached_db_kb: usize = shard_pages.iter().sum::<usize>() * 4;
    let mut cached_vlog_kb: usize =
        (kernel_common::storage::vlog::current_positions().iter().sum::<u64>() / 1024) as usize;
    let cached_init_mb: usize = (shard_cached.iter().sum::<usize>() * 4) / 1024;
    let free_init: usize = shard_free.iter().sum();
    DB_PAGES_FREE.store(free_init, Ordering::Relaxed);
    MON_DB_KB.store(cached_db_kb, Ordering::Relaxed);
    MON_CACHE_MB.store(cached_init_mb, Ordering::Relaxed);
    BOOT_MTIME.store(kernel_common::clint::mtime(), Ordering::Relaxed);
    {
        let (used, free, _) = ALLOCATOR.0.stats();
        MON_HEAP_USED_MB.store(used / 1024 / 1024, Ordering::Relaxed);
        MON_HEAP_FREE_MB.store(free / 1024 / 1024, Ordering::Relaxed);
        MON_SLAB_MB.store(InterruptSafeAllocator::slab_cached_bytes() / 1024 / 1024, Ordering::Relaxed);
    }
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    let mut last_touch_poll = kernel_common::clint::mtime();

    // Initial HDMI status render right after boot completes
    {
        let ch_info = node_mon.network.try_read().map(|n| n.channels_info()).unwrap_or_default();
        MON_PEERS_TOTAL.store(ch_info.total, Ordering::Relaxed);
        MON_PEERS_OUT.store(ch_info.outbound, Ordering::Relaxed);
        kernel_common::hdmi_fb::update_status(
            ch_info.total,
            last_stored_count as usize,
            last_confirmed_count as usize,
            0,
            cached_db_kb.saturating_add(cached_vlog_kb),
        );
    }

    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(hart_id, mtime, 0xF0);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        // 0. 100% lock-free multi-hart stall detector: if any core worker hart (0..=7) has not
        // updated `HART_DIAG` in > 5 seconds (using `saturating_sub` across X100/A100
        // ~30-tick `rdtime` skew), dump every hart's stage & age directly to UART0.
        if mtime.saturating_sub(last_stall_print) > seconds(5) {
            let mut stalled = false;
            for h in 0..=7 {
                let lt = HART_DIAG[h].last_tick.load(Ordering::Relaxed);
                if lt != 0 && mtime.saturating_sub(lt) > seconds(5) {
                    stalled = true;
                    break;
                }
            }
            if stalled {
                last_stall_print = mtime;
                uart::print_no_lock(b"[STALL-DIAG] nic=");
                uart::print_hex_no_lock(kernel_common::uboot::UBOOT_NIC_STAGE.load(Ordering::Relaxed));
                for h in 0..16 {
                    let lt = HART_DIAG[h].last_tick.load(Ordering::Relaxed);
                    let age_ms = if lt == 0 {
                        0
                    } else {
                        (mtime.saturating_sub(lt) * 1000 / CLINT_FREQ) as usize
                    };
                    let stg = HART_DIAG[h].stage.load(Ordering::Relaxed);
                    uart::print_no_lock(b" h");
                    uart::print_usize_no_lock(h);
                    uart::print_no_lock(b"=");
                    uart::print_hex_no_lock(stg);
                    uart::print_no_lock(b"/");
                    uart::print_usize_no_lock(age_ms);
                }
                uart::print_no_lock(b"\n");
            }
        }

        // 0b. USB HID touch wakeup + 2-minute idle HDMI power-off (non-blocking poll every 50 ms)
        if mtime.saturating_sub(last_touch_poll) > seconds(1) / 20 {
            if kernel_common::hdmi_fb::poll_power_management() {
                last_hdmi = 0;
            }
            last_touch_poll = mtime;
        }

        // 1. Hardware Waveshare HDMI SimpleFB dashboard refresh (100% lock-free `try_lock` + `cbo.clean`)
        if mtime.saturating_sub(last_hdmi) > seconds(1) {
            let stored_now = node_mon.ledger.block_count();
            let confirmed_now = node_mon.ledger.confirmed_count();
            let hdmi_bps = stored_now.saturating_sub(last_hdmi_stored);
            last_hdmi_stored = stored_now;
            let ch_info = node_mon.network.try_read().map(|n| n.channels_info()).unwrap_or_default();
            MON_PEERS_TOTAL.store(ch_info.total, Ordering::Relaxed);
            MON_PEERS_OUT.store(ch_info.outbound, Ordering::Relaxed);
            MON_BPS.store(hdmi_bps as usize, Ordering::Relaxed);
            let unchecked = node_mon.unchecked.len();
            let bpq = node_mon.block_processor.try_total_queue_len().unwrap_or(0);
            let aec = node_mon.active.try_read().map(|a| a.len()).unwrap_or(0);
            kernel_common::hdmi_fb::update_dashboard(
                ch_info.total,
                stored_now as usize,
                confirmed_now as usize,
                unchecked,
                bpq,
                aec,
                hdmi_bps as usize,
                MON_CPS.load(Ordering::Relaxed),
                cached_db_kb.saturating_add(cached_vlog_kb),
                MON_CACHE_MB.load(Ordering::Relaxed),
                MON_HEAP_USED_MB.load(Ordering::Relaxed),
            );
            last_hdmi = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 15 (HDMI+Mon) | Iters: {}",
                iterations
            );
            last_heartbeat = mtime;
            iterations = 0;
        }

        if mtime - last_tick > seconds(15) {
            let shard_max = kernel_common::storage::SHARD_SIZE_PAGES.load(Ordering::Relaxed);
            for i in 0..kernel_common::storage::SHARD_COUNT {
                if let Some(mut btree_guard) = kernel_common::storage::SHARDS[i].try_lock() {
                    if let Some(btree) = btree_guard.as_mut() {
                        shard_pages[i] = btree.page_count();
                        shard_free[i] = btree.capacity_remaining(shard_max) + btree.free_page_count();
                        shard_cached[i] = btree.bpm.cached_page_count();
                    }
                }
            }
            let total_pages: usize = shard_pages.iter().sum();
            let free_pages: usize = shard_free.iter().sum();
            let cached_pages: usize = shard_cached.iter().sum();
            let db_kb = total_pages * 4;
            let cache_mb = (cached_pages * 4) / 1024;
            cached_db_kb = db_kb;
            if let Some(v) = kernel_common::storage::vlog::try_total_kb() {
                cached_vlog_kb = v;
            }
            let total_db_kb = db_kb.saturating_add(cached_vlog_kb);

            let (used, free_heap) = match ALLOCATOR.0.try_stats() {
                Some((u, f, _)) => (u, f),
                None => (
                    MON_HEAP_USED_MB.load(Ordering::Relaxed) * 1024 * 1024,
                    MON_HEAP_FREE_MB.load(Ordering::Relaxed) * 1024 * 1024,
                ),
            };
            let slab_mb = InterruptSafeAllocator::try_slab_cached_bytes()
                .map(|b| b / 1024 / 1024)
                .unwrap_or_else(|| MON_SLAB_MB.load(Ordering::Relaxed));
            let stored_count = node_mon.ledger.block_count();
            let confirmed_count = node_mon.ledger.confirmed_count();

            let bps = stored_count.saturating_sub(last_stored_count) / 15;
            let cps = confirmed_count.saturating_sub(last_confirmed_count) / 15;
            last_stored_count = stored_count;
            last_confirmed_count = confirmed_count;

            let channels_info = node_mon.network.try_read().map(|n| n.channels_info()).unwrap_or_default();
            let online_stake = node_mon.online_reps.try_lock().map(|r| r.online_weight()).unwrap_or_default();
            let stake_nano = (online_stake.number() / (10u128.pow(30))) as usize;

            DB_PAGES_FREE.store(free_pages, Ordering::Relaxed);
            MON_DB_KB.store(db_kb, Ordering::Relaxed);
            MON_CACHE_MB.store(cache_mb, Ordering::Relaxed);
            MON_PEERS_TOTAL.store(channels_info.total, Ordering::Relaxed);
            MON_PEERS_OUT.store(channels_info.outbound, Ordering::Relaxed);
            MON_STAKE_NANO.store(stake_nano, Ordering::Relaxed);
            MON_BPS.store(bps as usize, Ordering::Relaxed);
            MON_CPS.store(cps as usize, Ordering::Relaxed);
            MON_HEAP_USED_MB.store(used / 1024 / 1024, Ordering::Relaxed);
            MON_HEAP_FREE_MB.store(free_heap / 1024 / 1024, Ordering::Relaxed);
            MON_SLAB_MB.store(slab_mb, Ordering::Relaxed);

            if total_db_kb >= 1024 {
                if cached_vlog_kb > 0 {
                    tracing::info!(
                        "[monitor] Heap: {} MB (slab-cached {} MB) | Cache: {} MB | DB: {} MB ({} MB B-Tree + {} MB VLOG, {} free) | Peers: {} ({} out) | Stake: {} | Rate: {} bps",
                        used / 1024 / 1024,
                        slab_mb,
                        cache_mb,
                        total_db_kb / 1024,
                        db_kb / 1024,
                        cached_vlog_kb / 1024,
                        free_pages,
                        channels_info.total,
                        channels_info.outbound,
                        stake_nano,
                        bps
                    );
                } else {
                    tracing::info!(
                        "[monitor] Heap: {} MB (slab-cached {} MB) | Cache: {} MB | DB: {} MB ({} free) | Peers: {} ({} out) | Stake: {} | Rate: {} bps",
                        used / 1024 / 1024,
                        slab_mb,
                        cache_mb,
                        total_db_kb / 1024,
                        free_pages,
                        channels_info.total,
                        channels_info.outbound,
                        stake_nano,
                        bps
                    );
                }
            } else {
                tracing::info!(
                    "[monitor] Heap: {} MB (slab-cached {} MB) | Cache: {} MB | DB: {} KB ({} free) | Peers: {} ({} out) | Stake: {} | Rate: {} bps",
                    used / 1024 / 1024,
                    slab_mb,
                    cache_mb,
                    total_db_kb,
                    free_pages,
                    channels_info.total,
                    channels_info.outbound,
                    stake_nano,
                    bps
                );
            }

            if tracing::enabled!(tracing::Level::DEBUG) {
                log_block_prof_debug();
                {
                    let mp = &rsnano_node::transport::MSG_PROF;
                    let ms = |idx: usize| (mp[7 + idx].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
                    let cnt = |idx: usize| mp[idx].load(Ordering::Relaxed) as usize;
                    tracing::debug!(
                        "   [msgprof] ascack={}/{}ms publish={}/{}ms confack={}/{}ms confreq={}/{}ms keepalive={}/{}ms ascreq={}/{}ms other={}/{}ms",
                        cnt(0), ms(0),
                        cnt(1), ms(1),
                        cnt(2), ms(2),
                        cnt(3), ms(3),
                        cnt(4), ms(4),
                        cnt(5), ms(5),
                        cnt(6), ms(6),
                    );
                }
                {
                    let st = node_mon.bootstrapper.get_state();
                    if let Some(g) = st.try_lock() {
                        let (rq, chans, inflight, at_limit) = g.diag_summary();
                        tracing::debug!(
                            "   [bsets] priority={} blocked={} running_queries={} channels={} inflight={} at_limit={}",
                            g.candidate_accounts.priority_len(),
                            g.candidate_accounts.blocked_len(),
                            rq,
                            chans,
                            inflight,
                            at_limit
                        );
                    };
                }
                let stats_col = node_mon.stats();
                {
                    static CINFO_TICK: AtomicUsize = AtomicUsize::new(0);
                    if CINFO_TICK.fetch_add(1, Ordering::Relaxed) % 4 == 0 {
                        let json = node_mon.container_info().into_json();
                        tracing::debug!("   [cinfo] {}", json);
                    }
                }
                {
                    use core::fmt::Write;
                    let mut bbuf = String::new();
                    for (key, val) in stats_col.iter() {
                        if *val > 0 && key.stat.starts_with("boot") {
                            if !bbuf.is_empty() {
                                bbuf.push_str(" | ");
                            }
                            let _ = write!(bbuf, "{}.{}={}", key.stat, key.detail, val);
                        }
                    }
                    if !bbuf.is_empty() {
                        tracing::debug!("   [bstats] {}", bbuf);
                    }
                }
                {
                    static VSTATS_TICK: AtomicUsize = AtomicUsize::new(0);
                    if VSTATS_TICK.fetch_add(1, Ordering::Relaxed) % 4 == 0 {
                        use core::fmt::Write;
                        let mut vbuf = String::new();
                        for (key, val) in stats_col.iter() {
                            let st = key.stat;
                            if *val > 0
                                && (st.contains("vote")
                                    || st.contains("election")
                                    || st.contains("confirm")
                                    || st.contains("rep_crawler"))
                            {
                                if !vbuf.is_empty() {
                                    vbuf.push_str(" | ");
                                }
                                let _ = write!(vbuf, "{}.{}={}", st, key.detail, val);
                            }
                        }
                        if !vbuf.is_empty() {
                            tracing::debug!("   [vstats] {}", vbuf);
                        }
                    }
                }
                {
                    use core::fmt::Write;
                    let mut sbuf = String::new();
                    for (key, val) in stats_col.iter() {
                        if (key.stat == "block_processor_result"
                            || key.stat == "block_processor_source")
                            && *val > 0
                        {
                            if !sbuf.is_empty() {
                                sbuf.push_str(" | ");
                            }
                            let _ = write!(sbuf, "{}: {}", key.detail, val);
                        }
                    }
                    if !sbuf.is_empty() {
                        tracing::debug!("   [stats] {}", sbuf);
                    }
                }
            }

            node_mon.tick_monitor_log_only();
            DB_PAGES_FREE.store(free_pages, Ordering::Relaxed);
            last_tick = mtime;
        }

        let _ = (&exec, hart_id, &mut idle_spins);
        // Hart 15 only runs 1 Hz HDMI/watchdog/stall-check tasks; pause in larger chunks to save A100 power.
        for _ in 0..4096 {
            core::hint::spin_loop();
        }
        iterations += 1;
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let hart_id: usize;
    unsafe {
        core::arch::asm!("mv {0}, tp", out(reg) hart_id);
    }
    if let Some(loc) = info.location() {
        kernel_common::watchdog::record_panic(hart_id, loc.file(), loc.line());
    } else {
        kernel_common::watchdog::record_panic(hart_id, "unknown", 0);
    }
    loop {
        uart::print_no_lock(b"\n[PANIC] hart=");
        uart::print_usize_no_lock(hart_id);
        uart::print_no_lock(b" system panicked");
        if let Some(loc) = info.location() {
            uart::print_no_lock(b" at ");
            uart::print_no_lock(loc.file().as_bytes());
            uart::print_no_lock(b":");
            uart::print_usize_no_lock(loc.line() as usize);
        }
        uart::print_no_lock(b"\n");
        use core::fmt::Write;
        let _ = write!(kernel_common::uart::UartWriter, "Message: {}\n", info.message());
        let t0 = kernel_common::clint::mtime();
        while kernel_common::clint::mtime().wrapping_sub(t0) < seconds(15) {
            core::hint::spin_loop();
        }
    }
}

/// Logs block-processor and storage stage profiling at DEBUG level.
fn log_block_prof_debug() {
    let bp = &rsnano_node::block_processing::BLOCK_PROF;
    let bp_ms = |i: usize| (bp[i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    let bp_n = |i: usize| bp[i].load(Ordering::Relaxed) as usize;
    tracing::debug!(
        "[prof] sig_ms={} ledger_ms={} post_ms={} batches={} blocks={} verified={} send_ms={} loop_ms={} prescan_ms={} sigwait_ms={} sighelp_ms={} sigwait_blocks={} post_build_ms={} post_tail_ms={}",
        bp_ms(0), bp_ms(1), bp_ms(2), bp_n(3), bp_n(4), bp_n(5), bp_ms(6), bp_ms(7),
        bp_ms(8), bp_ms(9), bp_ms(10), bp_n(11), bp_ms(12), bp_ms(13)
    );

    let sp = &kernel_common::storage::bpm::STORAGE_PROF;
    let sp_ms = |i: usize| (sp[i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    let sp_n = |i: usize| sp[i].load(Ordering::Relaxed) as usize;
    tracing::debug!(
        "[sprof] fetch_n={} fetch_ms={} read_n={} read_ms={} write_n={} write_ms={} search_n={} search_ms={} insert_n={} insert_ms={}",
        sp_n(0), sp_ms(1), sp_n(2), sp_ms(3), sp_n(4), sp_ms(5), sp_n(6), sp_ms(7), sp_n(8), sp_ms(9)
    );
    tracing::debug!(
        "[bexists] lock_wait_ms={} search_ms={} calls={}",
        sp_ms(10), sp_ms(11), sp_n(12)
    );

    for h in 0..16 {
        let acq = kernel_common::storage::LOCK_ACQ[h].load(Ordering::Relaxed);
        if acq > 0 {
            let hold_ms = (kernel_common::storage::LOCK_HOLD[h].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
            let wait_ms = (kernel_common::storage::LOCK_WAIT[h].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
            tracing::debug!(
                "[shardlock] hart={} acquires={} hold_ms={} wait_ms={}",
                h, acq, hold_ms, wait_ms
            );
        }
    }
    if let Some(t) = kernel_common::storage::LONG_HOLDS.try_lock() {
        for e in t.iter().flatten() {
            tracing::debug!(
                "[longhold] hart={} {}:{} total_ms={} count={}",
                e.0,
                e.1.file(),
                e.1.line(),
                (e.2 * 1000 / CLINT_FREQ) as usize,
                e.3
            );
        }
    }

    let lp = &rsnano_ledger::LEDGER_PROF;
    let lp_ms = |i: usize| (lp[i].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize;
    tracing::debug!(
        "[lprof] create_validator_ms={} validate_ms={} insert_ms={} prev_block_ms={} source_exists_ms={} get_pending_ms={} hash_exists_ms={} get_account_ms={} receivable_exists_ms={} now_ms={}",
        lp_ms(0), lp_ms(1), lp_ms(2), lp_ms(3), lp_ms(4), lp_ms(5), lp_ms(6), lp_ms(7), lp_ms(8), lp_ms(9)
    );

    let ws = &kernel_common::storage::wal::WAL_STATS;
    tracing::debug!(
        "[wal] checkpoints={} wal_pages={} applied_pages={} ckpt_ms={}",
        ws[0].load(Ordering::Relaxed),
        ws[1].load(Ordering::Relaxed),
        ws[2].load(Ordering::Relaxed),
        (ws[3].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize
    );
}

fn run_ledger_a_loop(
    node_arc: Arc<Node>,
    _exec: kernel_common::async_rt::Executor,
    _hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 6: Ledger-A (Stripe 0 Shards 0..21, WAL 0..32 & ConfirmingSet) loop enter");
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut last_node_tick = kernel_common::clint::mtime();
    let mut last_checkpoint = kernel_common::clint::mtime();
    let mut last_bpq_busy = 0u64;
    let mut iterations = 0;
    let mut idle_spins = 1u32;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(6, mtime, 0x60);
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::heartbeat_hart6(mtime);
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            tracing::debug!(
                "[heartbeat] Hart 6 (Ledger-A) | Iters: {} | Total Blocks: {} | BPQ: {}",
                iterations,
                node_arc.ledger.block_count(),
                node_arc.block_processor.total_queue_len()
            );
            iterations = 0;
            last_heartbeat = mtime;
        }

        let mut worked = false;
        let mut worked_blocks = false;

        // 1. Block validation + Stripe 0 (Shards 0..21) B-Tree mutations (while Hart 5 executes
        // Stripe 1 Shards 21..42 and Hart 7 executes Stripe 2 Shards 42..64 in parallel). Throttle
        // new block commits when ConfirmingSet has a deep queue (>= 16,384) so cementing can drain.
        if node_arc.confirming_set.len() < 16_384 {
            for _ in 0..8 {
                if kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire) {
                    break;
                }
                let mut batch_worked = false;
                if node_arc.block_processor.total_queue_len() > 0 {
                    hart_stage(6, 0x61);
                    kernel_common::watchdog::set_hart6_stage(1);
                    node_arc.block_processor.run_once();
                    worked = true;
                    worked_blocks = true;
                    batch_worked = true;
                }
                if node_arc.confirming_set.len() >= 128 {
                    hart_stage(6, 0x62);
                    kernel_common::watchdog::set_hart6_stage(2);
                    node_arc.confirming_set.run_once();
                }
                if !batch_worked
                    || node_arc.confirming_set.len() >= 16_384
                    || kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire)
                {
                    break;
                }
            }
        }
        if node_arc.confirming_set.len() > 0
            && !kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire)
            && (node_arc.block_processor.total_queue_len() == 0 || node_arc.confirming_set.len() >= 128)
        {
            hart_stage(6, 0x62);
            kernel_common::watchdog::set_hart6_stage(2);
            node_arc.confirming_set.run_once();
            worked = true;
        }

        // 2. Atomic WAL checkpoint at a transaction boundary (snapshotting Shards 0..32 on Hart 6
        // in parallel with Shards 32..64 on Hart 5, then offloading synchronous NVMe DMA writes to
        // Hart 7). If any shard approaches K3's hard `max_frames` ceiling (`NEED_URGENT_CHECKPOINT`),
        // synchronously flush bounded fair WAL relief before processing the next batch.
        let now_after = kernel_common::clint::mtime();
        let bpq_busy = worked_blocks
            || node_arc.block_processor.total_queue_len() > 0
            || !node_arc.inbound_message_queue.is_empty_relaxed();
        if bpq_busy {
            last_bpq_busy = now_after;
        }
        let burst_active = bpq_busy
            || (last_bpq_busy > 0 && now_after.saturating_sub(last_bpq_busy) < millis(500));
        let checkpoint_interval = if burst_active { seconds(5) } else { seconds(3) };
        if kernel_common::storage::bpm::NEED_URGENT_CHECKPOINT.load(Ordering::Acquire) {
            hart_stage(6, 0x63);
            kernel_common::watchdog::set_hart6_stage(3);
            let _ = kernel_common::storage::wal::checkpoint_urgent();
            last_checkpoint = kernel_common::clint::mtime();
            worked = true;
        } else if kernel_common::storage::bpm::NEED_CHECKPOINT.load(Ordering::Relaxed)
            || kernel_common::storage::wal::has_more_dirty()
            || now_after - last_checkpoint > checkpoint_interval
        {
            hart_stage(6, 0x64);
            kernel_common::watchdog::set_hart6_stage(4);
            if kernel_common::storage::wal::checkpoint_nonblocking() {
                last_checkpoint = kernel_common::clint::mtime();
                worked = true;
            }
        }

        // 3. Periodic node tick
        if mtime - last_node_tick > seconds(2) {
            hart_stage(6, 0x65);
            kernel_common::watchdog::set_hart6_stage(5);
            node_arc.tick();
            last_node_tick = mtime;
            worked = true;
        }
        kernel_common::watchdog::set_hart6_stage(0);

        iterations += 1;
        adaptive_pause_backoff(worked, &mut idle_spins);
    }
}

#[cfg(feature = "block-test")]
fn drain_async_events(exec: &kernel_common::async_rt::Executor) {
    exec.poll_timers();
    for _ in 0..8 {
        let mut any = false;
        for h in 0..16 {
            let len = exec.local_queues[h].lock().len();
            for _ in 0..len {
                if exec.run_once(h) {
                    any = true;
                }
            }
        }
        let inj_len = exec.injector_queue.lock().len();
        for _ in 0..inj_len {
            if exec.run_once(3) {
                any = true;
            }
        }
        if !any {
            break;
        }
    }
}

#[cfg(feature = "block-test")]
fn generate_deterministic_pow(
    root: &rsnano_core::Root,
    threshold: u64,
    nonce_state: &mut u64,
) -> (rsnano_core::WorkNonce, u64, u64) {
    use rsnano_core::DifficultyV1;
    let mut iters = 0u64;
    let start = kernel_common::clint::mtime_raw();
    loop {
        let base = nonce_state.wrapping_add(1);
        *nonce_state = nonce_state.wrapping_add(16);
        iters += 16;

        if let Some(found) = DifficultyV1::pow_search_16(root, base, threshold, 1) {
            let elapsed = kernel_common::clint::mtime_raw().wrapping_sub(start);
            return (found, elapsed, iters);
        }

        if iters % 16384 == 0 {
            kernel_common::watchdog::kick();
        }
    }
}

#[cfg(feature = "block-test")]
fn print_ticks_and_us(ticks: u64) {
    let ticks_per_us = (CLINT_FREQ / 1_000_000) as u128;
    let us_x100 = (ticks as u128 * 100) / ticks_per_us;
    let us_whole = (us_x100 / 100) as usize;
    let us_frac = (us_x100 % 100) as usize;
    uart::print_usize(us_whole);
    uart::print(b".");
    if us_frac < 10 {
        uart::print(b"0");
    }
    uart::print_usize(us_frac);
    uart::print(b" us (");
    uart::print_usize(ticks as usize);
    uart::print(b" ticks)");
}

#[cfg(feature = "block-test")]
fn print_bps(blocks: u64, ticks: u64) {
    if ticks == 0 {
        uart::print(b"inf");
        return;
    }
    let bps_x100 = (blocks as u128 * CLINT_FREQ as u128 * 100) / (ticks as u128);
    let whole = (bps_x100 / 100) as usize;
    let frac = (bps_x100 % 100) as usize;
    uart::print_usize(whole);
    uart::print(b".");
    if frac < 10 {
        uart::print(b"0");
    }
    uart::print_usize(frac);
    uart::print(b" blocks/sec");
}

#[cfg(feature = "block-test")]
fn run_deterministic_block_test(
    node: &Arc<Node>,
    exec: &kernel_common::async_rt::Executor,
) {
    kernel_common::watchdog::kick();
    uart::print(b"\n========================================================================\n");
    uart::print(b"[block-test] DETERMINISTIC BARE-METAL BLOCK GENERATION & PIPELINE TEST\n");
    uart::print(b"[block-test] Timer frequency: 24 MHz (24 ticks = 1 us)\n");
    uart::print(b"========================================================================\n");

    let st = rsnano_sha::blake2b::self_test();
    assert_eq!(st, 0, "[block-test] blake2b SIMD self-test failed");
    let ed_st = rsnano_sha::ed25519::self_test();
    assert_eq!(ed_st, 0, "[block-test] ed25519 16-way SIMD self-test failed");
    rsnano_sha::ed25519::init_radix16_precomp();
    // Drain one-time boot startup tasks before Phase 1 benchmark timing starts
    drain_async_events(exec);

    let key = rsnano_core::DEV_GENESIS_KEY.clone();
    let account = key.public_key().as_account();
    let rep = key.public_key();
    let link: rsnano_core::Link = rsnano_core::Account::from(1).into();
    let details = rsnano_core::BlockDetails::new(rsnano_core::Epoch::Epoch2, true, false, false);
    let threshold = node.network_params.work.threshold(&details);

    let mut prev_hash = node.latest(&account);
    let mut balance = node.balance(&account);
    let mut nonce_state: u64 = 0;

    // -------------------------------------------------------------------------
    // Phase 1: Single Block End-to-End Deterministic Breakdown
    // -------------------------------------------------------------------------
    let (work, pow_ticks, pow_iters) =
        generate_deterministic_pow(&rsnano_core::Root::from(prev_hash), threshold, &mut nonce_state);
    balance = balance - rsnano_core::Amount::raw(1);

    // Stage 1: Block Creation (Blake2b state block hashing + Ed25519 signing)
    let t0 = kernel_common::clint::mtime_raw();
    let block: rsnano_core::Block = rsnano_core::StateBlockArgs {
        key: &key,
        previous: prev_hash,
        representative: rep,
        balance,
        link,
        work,
    }
    .into();
    let hash = block.hash();
    let t1 = kernel_common::clint::mtime_raw();

    // Stage 2: Entry PoW Validation (Blake2b difficulty threshold verification)
    let pow_valid = node.network_params.work.validate_entry_block(&block);
    assert!(pow_valid, "[block-test] Entry PoW validation failed");
    let t2 = kernel_common::clint::mtime_raw();

    // Stage 3: BlockProcessor + SignatureChecker (Ed25519 verify) + BlockValidator + BlockInserter (B-Tree)
    let ctx = Arc::new(rsnano_node::block_processing::BlockContext::new(
        block,
        rsnano_node::block_processing::BlockSource::Local,
        rsnano_network::ChannelId::LOOPBACK,
    ));
    let pushed = node.block_processor.push(ctx);
    assert!(pushed, "[block-test] BlockProcessor push failed");
    node.block_processor.run_once();
    assert!(
        node.block_exists(&hash),
        "[block-test] Block not in ledger after BlockProcessor"
    );
    let t3 = kernel_common::clint::mtime_raw();

    // Stage 4: LedgerEventProcessor + ElectionSchedulers + ActiveElections Activation
    drain_async_events(exec);
    node.election_schedulers.run_once();
    drain_async_events(exec);
    assert!(
        node.is_active_hash(&hash),
        "[block-test] Block election did not activate in AEC"
    );
    let t4 = kernel_common::clint::mtime_raw();

    // Stage 5: Consensus Final Vote (Blake2b + Ed25519 sign) + VoteProcessor + ConfirmingSet Cementation
    let vote = Arc::new(rsnano_core::Vote::new_final(&key, alloc::vec![hash]));
    let vote_queued = node.vote_processor_queue.enqueue(
        vote,
        None,
        rsnano_core::VoteSource::Live,
        None,
    );
    assert!(vote_queued, "[block-test] VoteProcessorQueue enqueue failed");
    node.vote_processor.run_once();
    drain_async_events(exec);
    node.confirming_set.run_once();
    drain_async_events(exec);
    assert!(
        node.block_confirmed(&hash),
        "[block-test] Block not cemented after ConfirmingSet"
    );
    let t5 = kernel_common::clint::mtime_raw();

    // Stage 6: Persistent Storage Flush (B-Tree shards -> storage device)
    kernel_common::storage::flush_all_shards();
    let t6 = kernel_common::clint::mtime_raw();

    prev_hash = hash;

    let s1 = t1.wrapping_sub(t0);
    let s2 = t2.wrapping_sub(t1);
    let s3 = t3.wrapping_sub(t2);
    let s4 = t4.wrapping_sub(t3);
    let s5 = t5.wrapping_sub(t4);
    let s6 = t6.wrapping_sub(t5);
    let total_in_mem = t5.wrapping_sub(t0);
    let total_flushed = t6.wrapping_sub(t0);

    uart::print(b"\n--- Phase 1: Single Block Full Lifecycle Breakdown ---\n");
    uart::print(b"  [setup, excluded from totals] PoW Generation (");
    uart::print_usize(pow_iters as usize);
    uart::print(b" nonces):        ");
    print_ticks_and_us(pow_ticks);
    uart::print(b"\n  Stage 1 (Create + Blake2b + Ed25519 Sign): ");
    print_ticks_and_us(s1);
    uart::print(b"\n  Stage 2 (Entry PoW Validation):            ");
    print_ticks_and_us(s2);
    uart::print(b"\n  Stage 3 (BlockProc + SigVerify + B-Tree):  ");
    print_ticks_and_us(s3);
    uart::print(b"\n  Stage 4 (EventProc + Election Activate):   ");
    print_ticks_and_us(s4);
    uart::print(b"\n  Stage 5 (Vote Sign/Verify + Cementation):  ");
    print_ticks_and_us(s5);
    uart::print(b"\n  Stage 6 (B-Tree Shards Storage Flush):     ");
    print_ticks_and_us(s6);
    uart::print(b"\n  ----------------------------------------------------\n");
    uart::print(b"  Total Pipeline (Stages 1-5, In-Memory):    ");
    print_ticks_and_us(total_in_mem);
    uart::print(b" -> ");
    print_bps(1, total_in_mem);
    uart::print(b"\n  Total Pipeline (Stages 1-6, With Flush):   ");
    print_ticks_and_us(total_flushed);
    uart::print(b" -> ");
    print_bps(1, total_flushed);
    uart::print(b"\n");

    // -------------------------------------------------------------------------
    // Phase 2: Multi-Block (64 Blocks) Deterministic Batch Pipeline Benchmark
    // -------------------------------------------------------------------------
    const BATCH_COUNT: u64 = 64;
    let mut batch_pow_ticks = 0u64;
    let mut batch_pow_iters = 0u64;

    // Setup: Precompute deterministic PoW nonces for all blocks in the chain
    let mut works = alloc::vec::Vec::with_capacity(BATCH_COUNT as usize);
    let mut setup_prev = prev_hash;
    let mut setup_bal = balance;
    for _ in 0..BATCH_COUNT {
        kernel_common::watchdog::kick();
        let (b_work, b_pow_t, b_pow_i) = generate_deterministic_pow(
            &rsnano_core::Root::from(setup_prev),
            threshold,
            &mut nonce_state,
        );
        batch_pow_ticks += b_pow_t;
        batch_pow_iters += b_pow_i;
        works.push(b_work);

        setup_bal = setup_bal - rsnano_core::Amount::raw(1);
        let blk: rsnano_core::Block = rsnano_core::StateBlockArgs {
            key: &key,
            previous: setup_prev,
            representative: rep,
            balance: setup_bal,
            link,
            work: b_work,
        }
        .into();
        setup_prev = blk.hash();
    }

    // Stage 1: Batch Block Creation (Construct + Blake2b Hash + Ed25519 Sign for all blocks)
    let mut blocks = alloc::vec::Vec::with_capacity(BATCH_COUNT as usize);
    let mut hashes = alloc::vec::Vec::with_capacity(BATCH_COUNT as usize);
    let s1_start = kernel_common::clint::mtime_raw();
    for i in 0..BATCH_COUNT as usize {
        balance = balance - rsnano_core::Amount::raw(1);
        let b_block: rsnano_core::Block = rsnano_core::StateBlockArgs {
            key: &key,
            previous: prev_hash,
            representative: rep,
            balance,
            link,
            work: works[i],
        }
        .into();
        let b_hash = b_block.hash();
        prev_hash = b_hash;
        hashes.push(b_hash);
        blocks.push(b_block);
    }
    let s1_end = kernel_common::clint::mtime_raw();
    let batch_s1 = s1_end.wrapping_sub(s1_start);

    // Stage 2: Batch Entry PoW Validation (16-way SIMD difficulty threshold verification)
    let s2_start = kernel_common::clint::mtime_raw();
    let mut pow_idx = 0usize;
    while pow_idx + 16 <= blocks.len() {
        let chunk: [&rsnano_core::Block; 16] = core::array::from_fn(|k| &blocks[pow_idx + k]);
        let flags = node.network_params.work.validate_entry_blocks_16(chunk);
        for ok in flags {
            assert!(ok, "[block-test] Batch entry PoW validation failed");
        }
        pow_idx += 16;
    }
    for b in &blocks[pow_idx..] {
        let b_pow_ok = node.network_params.work.validate_entry_block(b);
        assert!(b_pow_ok, "[block-test] Batch entry PoW validation failed");
    }
    let s2_end = kernel_common::clint::mtime_raw();
    let batch_s2 = s2_end.wrapping_sub(s2_start);

    // Stage 3: BlockProcessor Ingestion (True Batch Processing & Ledger Insertion)
    let s3_start = kernel_common::clint::mtime_raw();
    for b in &blocks {
        let b_ctx = Arc::new(rsnano_node::block_processing::BlockContext::new(
            b.clone(),
            rsnano_node::block_processing::BlockSource::Local,
            rsnano_network::ChannelId::LOOPBACK,
        ));
        assert!(node.block_processor.push(b_ctx));
    }
    node.block_processor.run_once();
    let s3_end = kernel_common::clint::mtime_raw();
    let batch_s3 = s3_end.wrapping_sub(s3_start);

    for h in &hashes {
        assert!(node.block_exists(h), "[block-test] Batch block missing from ledger");
    }

    // Stage 4 & 5: Consensus (Election Schedulers, Bundled Final Vote, Quorum & Cementation)
    // Create a single bundled final vote containing all hashes in the batch (Nano protocol max: 255 hashes)
    let vote_t0 = kernel_common::clint::mtime_raw();
    let bundled_vote = Arc::new(rsnano_core::Vote::new_final(&key, hashes.clone()));
    let vote_t1 = kernel_common::clint::mtime_raw();
    let mut batch_s4 = 0u64;
    let mut batch_s5 = vote_t1.wrapping_sub(vote_t0);

    for i in 0..BATCH_COUNT as usize {
        if node.block_confirmed(&hashes[i]) {
            continue;
        }
        kernel_common::watchdog::kick();

        let t4_0 = kernel_common::clint::mtime_raw();
        drain_async_events(exec);
        if !node.is_active_hash(&hashes[i]) && !node.block_confirmed(&hashes[i]) {
            node.election_schedulers.run_once();
            drain_async_events(exec);
        }
        let t4_1 = kernel_common::clint::mtime_raw();
        batch_s4 += t4_1.wrapping_sub(t4_0);

        if node.block_confirmed(&hashes[i]) {
            continue;
        }
        assert!(
            node.is_active_hash(&hashes[i]),
            "[block-test] Batch block {} did not activate in AEC",
            i
        );

        let t5_0 = kernel_common::clint::mtime_raw();
        // Apply triggered cached votes from VoteCache first; enqueue bundled_vote if not yet cached
        node.vote_cache_processor.run_once();
        node.vote_processor.run_once();
        drain_async_events(exec);
        node.confirming_set.run_once();
        drain_async_events(exec);
        if !node.block_confirmed(&hashes[i]) {
            assert!(node.vote_processor_queue.enqueue(
                bundled_vote.clone(),
                None,
                rsnano_core::VoteSource::Live,
                None,
            ));
            node.vote_processor.run_once();
            drain_async_events(exec);
            node.confirming_set.run_once();
            drain_async_events(exec);
        }
        assert!(
            node.block_confirmed(&hashes[i]),
            "[block-test] Batch block {} not cemented after ConfirmingSet",
            i
        );
        let t5_1 = kernel_common::clint::mtime_raw();
        batch_s5 += t5_1.wrapping_sub(t5_0);
    }

    let f0 = kernel_common::clint::mtime_raw();
    kernel_common::storage::flush_all_shards();
    let f1 = kernel_common::clint::mtime_raw();
    let batch_s6 = f1.wrapping_sub(f0);

    let batch_in_mem = batch_s1 + batch_s2 + batch_s3 + batch_s4 + batch_s5;
    let batch_with_flush = batch_in_mem + batch_s6;

    assert_eq!(node.ledger.block_count(), (2 + BATCH_COUNT) as usize);
    assert_eq!(node.ledger.confirmed_count(), (2 + BATCH_COUNT) as usize);

    uart::print(b"\n--- Phase 2: 64-Block Deterministic Chain Summary (Per-Block Avg) ---\n");
    uart::print(b"  [setup, excluded from throughput] Avg PoW Generation (");
    uart::print_usize((batch_pow_iters / BATCH_COUNT) as usize);
    uart::print(b" nonces/blk):     ");
    print_ticks_and_us(batch_pow_ticks / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 1 (Create + Hash + Sign):        ");
    print_ticks_and_us(batch_s1 / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 2 (Entry PoW Validation):        ");
    print_ticks_and_us(batch_s2 / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 3 (BlockProc + Sig + B-Tree):    ");
    print_ticks_and_us(batch_s3 / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 4 (EventProc + Election Sched):  ");
    print_ticks_and_us(batch_s4 / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 5 (Vote + Quorum + Cement):      ");
    print_ticks_and_us(batch_s5 / BATCH_COUNT);
    uart::print(b"\n  Avg Stage 6 (Amortized Storage Flush):     ");
    print_ticks_and_us(batch_s6 / BATCH_COUNT);
    uart::print(b"\n  ----------------------------------------------------\n");
    uart::print(b"  Avg Per-Block Time (Stages 1-5 In-Memory): ");
    print_ticks_and_us(batch_in_mem / BATCH_COUNT);
    uart::print(b"\n  Avg Per-Block Time (Stages 1-6 Batched):   ");
    print_ticks_and_us(batch_with_flush / BATCH_COUNT);
    uart::print(b"\n  Deterministic Throughput (Stages 1-5):     ");
    print_bps(BATCH_COUNT, batch_in_mem);
    uart::print(b"\n  Deterministic Throughput (Stages 1-6):     ");
    print_bps(BATCH_COUNT, batch_with_flush);
    uart::print(b"\n  Ledger Verified: stored=");
    uart::print_usize(node.ledger.block_count() as usize);
    uart::print(b", confirmed=");
    uart::print_usize(node.ledger.confirmed_count() as usize);
    uart::print(b"\n========================================================================\n\n");

    let bps_whole = if batch_with_flush > 0 {
        ((BATCH_COUNT as u128 * CLINT_FREQ as u128) / (batch_with_flush as u128)) as usize
    } else {
        0
    };
    kernel_common::hdmi_fb::set_test_bps(bps_whole);
    kernel_common::hdmi_fb::update_status(
        0,
        node.ledger.block_count() as usize,
        node.ledger.confirmed_count() as usize,
        bps_whole,
        0,
    );
}

/// Hart 1 loop section time in CLINT ticks: [net poll + rpc, message processor, sig checker, executor].
static HART1_PROF: [core::sync::atomic::AtomicU64; 4] = [const { core::sync::atomic::AtomicU64::new(0) }; 4];

/// Per-hart A100 crypto worker busy time (CLINT ticks), indexed by hart id (only 8..=14 used):
/// block signature verification (sync + background), vote verification, and inbound
/// message-processing assist. Used to tell whether Ed25519 capacity limits end-to-end BPS.
static CRYPTO_SIG_TICKS: [core::sync::atomic::AtomicU64; 16] = [const { core::sync::atomic::AtomicU64::new(0) }; 16];
static CRYPTO_SIG_N: [core::sync::atomic::AtomicU64; 16] = [const { core::sync::atomic::AtomicU64::new(0) }; 16];
static CRYPTO_VOTE_TICKS: [core::sync::atomic::AtomicU64; 16] = [const { core::sync::atomic::AtomicU64::new(0) }; 16];
static CRYPTO_MSG_TICKS: [core::sync::atomic::AtomicU64; 16] = [const { core::sync::atomic::AtomicU64::new(0) }; 16];

fn run_maintenance_and_network_loop(
    node_arc: Arc<Node>,
    _exec: kernel_common::async_rt::Executor,
    _hart_id: usize,
) -> ! {
    tracing::debug!("[boot] Hart 1: Maintenance & Network loop enter");
    let mut last_heartbeat = kernel_common::clint::mtime();
    let mut last_watchdog = kernel_common::clint::mtime();
    let mut iterations = 0;

    let mut last_ping = kernel_common::clint::mtime();
    let mut last_net_active = 0u64;
    loop {
        let mtime = kernel_common::clint::mtime();
        hart_beat(1, mtime, 0x10);

        // 0. Process delegated storage requests from other harts
        kernel_common::storage::process_delegated_requests();

        let mut retry_net = false;
        let mut net_active = false;
        let mut pending_rpc = None;
        let mut pending_dash = None;
        let hp0 = kernel_common::clint::mtime();
        {
            let _intr = kernel_common::uart::InterruptGuard::new();
            kernel_common::net::HART1_WANTS_NET.store(true, Ordering::Release);
            hart_stage(1, 0x11);
            let mut ctx = kernel_common::net::NET.lock();
            if let Some(ref mut ctx_val) = *ctx {
                hart_stage(1, 0x12);
                net_active = ctx_val.poll(mtime);
                hart_stage(1, 0x13);
                pending_rpc = poll_rpc_request(ctx_val);
                hart_stage(1, 0x14);
                pending_dash = handle_dashboard_server(ctx_val);

                if mtime - last_ping > seconds(5) {
                    let gw = kernel_common::net::get_net_config().gateway;
                    ctx_val.ping(kernel_common::smoltcp::wire::Ipv4Address::new(
                        gw[0], gw[1], gw[2], gw[3],
                    ));
                    last_ping = mtime;
                }
            } else {
                if mtime - last_ping > seconds(30) {
                    retry_net = true;
                    last_ping = mtime;
                }
            }
            drop(ctx);
            kernel_common::net::HART1_WANTS_NET.store(false, Ordering::Release);
        }

        if let Some(dash_req) = pending_dash {
            let (sock_idx, resp_str) = match dash_req {
                PendingDashboardReq::Metrics { sock_idx } => {
                    (sock_idx, format_dashboard_metrics_json(&node_arc))
                }
                PendingDashboardReq::StressBatch {
                    sock_idx,
                    first_line,
                    body,
                } => (
                    sock_idx,
                    handle_dashboard_stress_batch(&node_arc, &first_line, &body),
                ),
                PendingDashboardReq::Rpc { sock_idx, req_str } => {
                    let handler = RpcCommandHandler::new(node_arc.clone(), false);
                    let server = BareMetalRpcServer::new(handler);
                    let resp = server.handle_request(&req_str).unwrap_or_else(|| {
                        alloc::string::String::from(
                            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n",
                        )
                    });
                    (sock_idx, resp)
                }
            };
            let _intr = kernel_common::uart::InterruptGuard::new();
            kernel_common::net::HART1_WANTS_NET.store(true, Ordering::Release);
            let mut ctx = kernel_common::net::NET.lock();
            if let Some(ref mut ctx_val) = *ctx {
                send_dashboard_response(ctx_val, sock_idx, resp_str.as_bytes());
            }
            drop(ctx);
            kernel_common::net::HART1_WANTS_NET.store(false, Ordering::Release);
        }

        if let Some((sock_idx, req_str, enable_control)) = pending_rpc {
            let handler = RpcCommandHandler::new(node_arc.clone(), enable_control);
            let server = BareMetalRpcServer::new(handler);
            let resp_str = server.handle_request(&req_str).unwrap_or_else(|| {
                alloc::string::String::from("HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")
            });
            let _intr = kernel_common::uart::InterruptGuard::new();
            kernel_common::net::HART1_WANTS_NET.store(true, Ordering::Release);
            let mut ctx = kernel_common::net::NET.lock();
            if let Some(ref mut ctx_val) = *ctx {
                send_rpc_response(ctx_val, sock_idx, &resp_str);
            }
            drop(ctx);
            kernel_common::net::HART1_WANTS_NET.store(false, Ordering::Release);
        }

        HART1_PROF[0].fetch_add(kernel_common::clint::mtime() - hp0, Ordering::Relaxed);
        if retry_net {
            tracing::warn!("[net] Retrying network initialization...");
            if let Some(new_ctx) = kernel_common::net::init_uboot_net() {
                let _intr = kernel_common::uart::InterruptGuard::new();
                *kernel_common::net::NET.lock() = Some(new_ctx);
                tracing::info!("[net] Network initialized successfully!");
            }
        }

        // 2. Heartbeat & Watchdog
        if mtime - last_watchdog > seconds(1) {
            kernel_common::watchdog::kick();
            last_watchdog = mtime;
        }

        if mtime - last_heartbeat > seconds(10) {
            let processed = node_arc
                .message_processor
                .try_lock()
                .map(|m| m.total_processed())
                .unwrap_or(0);
            tracing::debug!(
                "[heartbeat] Hart 1 (Maint+Net) | Iters: {} | Msgs: {} | ms net={} msgproc={} sig={} exec={}",
                iterations,
                processed,
                (HART1_PROF[0].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize,
                (HART1_PROF[1].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize,
                (HART1_PROF[2].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize,
                (HART1_PROF[3].load(Ordering::Relaxed) * 1000 / CLINT_FREQ) as usize
            );
            last_heartbeat = mtime;
            iterations = 0;
        }

        iterations += 1;

        // Release NET.lock() so worker harts can acquire NET.lock() for 256 KB TCP socket
        // reads/writes and WebSocket handshakes without starving. When worker tasks are actively
        // waiting on `lock_net_worker()`, yield up to ~200 us until they drain their socket calls.
        if net_active {
            last_net_active = mtime;
        }
        let wire_busy = net_active
            || (last_net_active > 0 && mtime.saturating_sub(last_net_active) < CLINT_FREQ / 3_333);
        if kernel_common::net::NET_WORKERS_WAITING.load(Ordering::Acquire) > 0 {
            let yield_cap = CLINT_FREQ / 5_000;
            let pause_start = kernel_common::clint::mtime();
            while kernel_common::net::NET_WORKERS_WAITING.load(Ordering::Relaxed) > 0
                && kernel_common::clint::mtime().wrapping_sub(pause_start) < yield_cap
            {
                core::hint::spin_loop();
            }
        } else if !wire_busy && !node_arc.signature_checker.is_empty_relaxed() {
            let hs = kernel_common::clint::mtime();
            let n = node_arc.signature_checker.help_verify();
            let dt = kernel_common::clint::mtime() - hs;
            HART1_PROF[2].fetch_add(dt, Ordering::Relaxed);
            if n > 0 {
                CRYPTO_SIG_TICKS[1].fetch_add(dt, Ordering::Relaxed);
                CRYPTO_SIG_N[1].fetch_add(n as u64, Ordering::Relaxed);
            }
        } else {
            let pause_ticks = if wire_busy {
                CLINT_FREQ / 64_000
            } else {
                CLINT_FREQ / 5_000
            };
            let pause_start = kernel_common::clint::mtime();
            while kernel_common::clint::mtime().wrapping_sub(pause_start) < pause_ticks {
                core::hint::spin_loop();
            }
        }
    }
}
