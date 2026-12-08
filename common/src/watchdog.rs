//! SpacemiT K3 Watchdog Driver
//!
//! Probes `WDT_BASE` trap-safely after `trap::init()` so unmapped or disabled
//! watchdog MMIO on SpacemiT K3 never causes an unhandled load/store fault.

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

#[cfg(target_arch = "riscv64")]
const WDT_BASE: usize = crate::soc::WDT_BASE;

// Register offsets
#[cfg(target_arch = "riscv64")]
const WDT_WFAR: usize = 0xb0; // Write Fault Address Register (Unlock 1)
#[cfg(target_arch = "riscv64")]
const WDT_WSAR: usize = 0xb4; // Write Service Address Register (Unlock 2)
#[cfg(target_arch = "riscv64")]
const WDT_WCR: usize = 0xc8; // Watchdog Control Register (Kick)
#[cfg(target_arch = "riscv64")]
const WDT_WMER: usize = 0xb8; // Watchdog Mode Enable Register

static HART6_LAST_HEARTBEAT_MTIME: AtomicU64 = AtomicU64::new(0);
static HART0_LAST_HEARTBEAT_MTIME: AtomicU64 = AtomicU64::new(0);
static HART0_STAGE: AtomicU8 = AtomicU8::new(0);
static HART5_STAGE: AtomicU8 = AtomicU8::new(0);
static HART6_STAGE: AtomicU8 = AtomicU8::new(0);
static HART0_TASK_NAME: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static FATAL_STALL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PANIC_HART: AtomicU8 = AtomicU8::new(0xFF);
static PANIC_LINE: AtomicU64 = AtomicU64::new(0);
static PANIC_FILE: [AtomicU64; 6] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static TRAP_HART: AtomicU8 = AtomicU8::new(0xFF);
static TRAP_SCAUSE: AtomicU64 = AtomicU64::new(0);
static TRAP_SEPC: AtomicU64 = AtomicU64::new(0);
static TRAP_STVAL: AtomicU64 = AtomicU64::new(0);
#[cfg(target_arch = "riscv64")]
static WDT_STATUS: AtomicU8 = AtomicU8::new(2); // 2 = APB clock-gated on SpacemiT K3 (P1 PMIC WDT handled via I2C8)
#[cfg(target_arch = "riscv64")]
static STALL_REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(target_arch = "riscv64")]
#[inline]
fn wdt_accessible() -> bool {
    match WDT_STATUS.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // Do not probe unclocked APB watchdog slaves: on SpacemiT K3, `watchdog@d4014000`
            // has its APB clock/reset gated in U-Boot, and reading an unclocked APB slave
            // stalls PREADY indefinitely without raising a CPU exception.
            WDT_STATUS.store(2, Ordering::Relaxed);
            false
        }
    }
}

/// Records that Hart 6 (Ledger Coordinator) is alive and making progress.
#[inline]
pub fn heartbeat_hart6(mtime: u64) {
    HART6_LAST_HEARTBEAT_MTIME.store(mtime, Ordering::Relaxed);
}

/// Records that Hart 0 (VoteProc) is alive and making progress.
#[inline]
pub fn heartbeat_hart0(mtime: u64) {
    HART0_LAST_HEARTBEAT_MTIME.store(mtime, Ordering::Relaxed);
}

/// Records the current execution stage of Hart 0 for lock-free stall diagnostics.
#[inline]
pub fn set_hart0_stage(stage: u8) {
    HART0_STAGE.store(stage, Ordering::Relaxed);
}

/// Returns the last recorded Hart 0 execution stage.
#[inline]
pub fn hart0_stage() -> u8 {
    HART0_STAGE.load(Ordering::Relaxed)
}

/// Records the name of the async task currently being polled on Hart 0 (up to 24 ASCII bytes).
#[inline]
pub fn set_hart0_task_name(name: Option<&str>) {
    let mut raw = [0u8; 24];
    if let Some(s) = name {
        let bytes = s.as_bytes();
        let n = bytes.len().min(24);
        raw[..n].copy_from_slice(&bytes[..n]);
    }
    HART0_TASK_NAME[0].store(u64::from_le_bytes(raw[0..8].try_into().unwrap()), Ordering::Relaxed);
    HART0_TASK_NAME[1].store(u64::from_le_bytes(raw[8..16].try_into().unwrap()), Ordering::Relaxed);
    HART0_TASK_NAME[2].store(u64::from_le_bytes(raw[16..24].try_into().unwrap()), Ordering::Relaxed);
}

/// Copies the current Hart 0 async task name into `buf` and returns it as a `&str`.
pub fn hart0_task_name(buf: &mut [u8; 24]) -> &str {
    buf[0..8].copy_from_slice(&HART0_TASK_NAME[0].load(Ordering::Relaxed).to_le_bytes());
    buf[8..16].copy_from_slice(&HART0_TASK_NAME[1].load(Ordering::Relaxed).to_le_bytes());
    buf[16..24].copy_from_slice(&HART0_TASK_NAME[2].load(Ordering::Relaxed).to_le_bytes());
    let len = buf.iter().position(|&b| b == 0).unwrap_or(24);
    core::str::from_utf8(&buf[..len]).unwrap_or("")
}

/// Returns the age of Hart 0's last heartbeat in milliseconds (0 if not started).
#[inline]
pub fn hart0_age_ms() -> u64 {
    #[cfg(target_arch = "riscv64")]
    {
        let last = HART0_LAST_HEARTBEAT_MTIME.load(Ordering::Relaxed);
        if last == 0 {
            0
        } else {
            crate::clint::mtime().saturating_sub(last) * 1000 / crate::clint::FREQ
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

/// Returns the age of Hart 6's last heartbeat in milliseconds (0 if not started).
#[inline]
pub fn hart6_age_ms() -> u64 {
    #[cfg(target_arch = "riscv64")]
    {
        let last = HART6_LAST_HEARTBEAT_MTIME.load(Ordering::Relaxed);
        if last == 0 {
            0
        } else {
            crate::clint::mtime().saturating_sub(last) * 1000 / crate::clint::FREQ
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

/// Marks an unrecoverable trap or panic on any hart so `kick()` stops feeding the hardware watchdog.
#[inline]
pub fn mark_fatal_stall() {
    FATAL_STALL.store(true, Ordering::SeqCst);
}

#[inline]
pub fn is_fatal_stall() -> bool {
    FATAL_STALL.load(Ordering::Relaxed)
}

#[inline]
pub fn set_hart5_stage(stage: u8) {
    HART5_STAGE.store(stage, Ordering::Relaxed);
}

#[inline]
pub fn hart5_stage() -> u8 {
    HART5_STAGE.load(Ordering::Relaxed)
}

#[inline]
pub fn set_hart6_stage(stage: u8) {
    HART6_STAGE.store(stage, Ordering::Relaxed);
}

#[inline]
pub fn hart6_stage() -> u8 {
    HART6_STAGE.load(Ordering::Relaxed)
}

/// Records the first panic location lock-free so `/api/metrics` can report it without UART.
pub fn record_panic(hart_id: usize, file: &str, line: u32) {
    if PANIC_HART
        .compare_exchange(0xFF, hart_id as u8, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        let mut raw = [0u8; 48];
        let bytes = file.as_bytes();
        // Keep the trailing 48 bytes so crate/file name is always preserved.
        let src = if bytes.len() > 48 {
            &bytes[bytes.len() - 48..]
        } else {
            bytes
        };
        raw[..src.len()].copy_from_slice(src);
        for i in 0..6 {
            let chunk: [u8; 8] = raw[i * 8..(i + 1) * 8].try_into().unwrap();
            PANIC_FILE[i].store(u64::from_le_bytes(chunk), Ordering::Relaxed);
        }
        PANIC_LINE.store(line as u64, Ordering::Release);
    }
    mark_fatal_stall();
}

/// Returns `(hart_id, file_tail, line)` if any hart has recorded a panic.
pub fn panic_info(buf: &mut [u8; 48]) -> Option<(u8, &str, u64)> {
    let hart = PANIC_HART.load(Ordering::Acquire);
    if hart == 0xFF {
        return None;
    }
    let line = PANIC_LINE.load(Ordering::Acquire);
    for i in 0..6 {
        buf[i * 8..(i + 1) * 8].copy_from_slice(&PANIC_FILE[i].load(Ordering::Relaxed).to_le_bytes());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(48);
    let file = core::str::from_utf8(&buf[..len]).unwrap_or("");
    Some((hart, file, line))
}

/// Records the first fatal hardware trap lock-free so `/api/metrics` can report it without UART.
pub fn record_trap(hart_id: usize, scause: usize, sepc: usize, stval: usize) {
    if TRAP_HART
        .compare_exchange(0xFF, hart_id as u8, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        TRAP_SCAUSE.store(scause as u64, Ordering::Relaxed);
        TRAP_SEPC.store(sepc as u64, Ordering::Relaxed);
        TRAP_STVAL.store(stval as u64, Ordering::Release);
    }
    mark_fatal_stall();
}

/// Returns `(hart_id, scause, sepc, stval)` if any hart has recorded a fatal trap.
pub fn trap_info() -> Option<(u8, u64, u64, u64)> {
    let hart = TRAP_HART.load(Ordering::Acquire);
    if hart == 0xFF {
        return None;
    }
    let stval = TRAP_STVAL.load(Ordering::Acquire);
    let scause = TRAP_SCAUSE.load(Ordering::Relaxed);
    let sepc = TRAP_SEPC.load(Ordering::Relaxed);
    Some((hart, scause, sepc, stval))
}

/// "Kicks" (pings) the hardware watchdog to reset its counter if mapped.
pub fn kick() {
    #[cfg(target_arch = "riscv64")]
    {
        if !wdt_accessible() || FATAL_STALL.load(Ordering::Relaxed) {
            return;
        }
        let now = crate::clint::mtime();
        let last_h6 = HART6_LAST_HEARTBEAT_MTIME.load(Ordering::Relaxed);
        let h6_stalled = last_h6 != 0 && now.saturating_sub(last_h6) > 60 * crate::clint::FREQ;
        let last_h0 = HART0_LAST_HEARTBEAT_MTIME.load(Ordering::Relaxed);
        let h0_stalled = last_h0 != 0 && now.saturating_sub(last_h0) > 60 * crate::clint::FREQ;
        if h6_stalled || h0_stalled {
            if !STALL_REPORTED.swap(true, Ordering::Relaxed) {
                let h6_age_s = if last_h6 == 0 {
                    0
                } else {
                    (now.saturating_sub(last_h6) / crate::clint::FREQ) as usize
                };
                let h0_age_s = if last_h0 == 0 {
                    0
                } else {
                    (now.saturating_sub(last_h0) / crate::clint::FREQ) as usize
                };
                crate::uart::print_no_lock(b"\n[WDT] Heartbeat stall >60s (withholding kick): h6_age_s=");
                crate::uart::print_usize_no_lock(h6_age_s);
                crate::uart::print_no_lock(b" h0_age_s=");
                crate::uart::print_usize_no_lock(h0_age_s);
                crate::uart::print_no_lock(b" h0_stage=");
                crate::uart::print_usize_no_lock(hart0_stage() as usize);
                let mut task_buf = [0u8; 24];
                let task_name = hart0_task_name(&mut task_buf);
                if !task_name.is_empty() {
                    crate::uart::print_no_lock(b" h0_task=");
                    crate::uart::print_no_lock(task_name.as_bytes());
                }
                crate::uart::print_no_lock(b" observer_hart=");
                crate::uart::print_usize_no_lock(crate::uart::current_hart_id());
                crate::uart::print_no_lock(b"\n");
            }
            return;
        }
        STALL_REPORTED.store(false, Ordering::Relaxed);
        unsafe {
            let base = WDT_BASE as *mut u32;

            // 1. Clear watchdog timer status register (0xC0)
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);
            base.add(0xc0 / 4).write_volatile(0x0000);

            // 2. Reset/kick watchdog timer counter register (0xC8)
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);
            base.add(WDT_WCR / 4).write_volatile(0x0001);
        }
    }
}

/// Disables the watchdog if mapped.
pub fn disable() {
    #[cfg(target_arch = "riscv64")]
    {
        if !wdt_accessible() {
            return;
        }
        unsafe {
            let base = WDT_BASE as *mut u32;

            // 1. Unlock sequence
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);

            // 2. Disable mode
            base.add(WDT_WMER / 4).write_volatile(0x0000);
        }
    }
}

/// Re-enables the SpacemiT hardware watchdog in system-reset mode (`WE | WRIE = 0x0003`)
/// after single-threaded boot initialization completes, if mapped.
pub fn enable() {
    #[cfg(target_arch = "riscv64")]
    {
        let now = crate::clint::mtime();
        STALL_REPORTED.store(false, Ordering::Relaxed);
        HART6_LAST_HEARTBEAT_MTIME.store(now, Ordering::Relaxed);
        HART0_LAST_HEARTBEAT_MTIME.store(now, Ordering::Relaxed);
        if !wdt_accessible() {
            return;
        }
        unsafe {
            let base = WDT_BASE as *mut u32;

            // 1. Clear status register (0xC0)
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);
            base.add(0xc0 / 4).write_volatile(0x0000);

            // 2. Reset counter register (0xC8)
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);
            base.add(WDT_WCR / 4).write_volatile(0x0001);

            // 3. Enable counter + reset generation on timeout (`WE | WRIE = 0x0003`)
            base.add(WDT_WFAR / 4).write_volatile(0xbaba);
            base.add(WDT_WSAR / 4).write_volatile(0xeb10);
            base.add(WDT_WMER / 4).write_volatile(0x0003);
        }
    }
}
