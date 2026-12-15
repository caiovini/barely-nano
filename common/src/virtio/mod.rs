//! Generic VirtIO MMIO v2 Transport & Split Virtqueue Implementation
//!
//! Targets standard RISC-V `virt` machines (QEMU `virtio-mmio` modern v2 devices at
//! `0x1000_1000 .. 0x1000_8000`). Runs in identity-mapped S-mode without paging, so
//! heap addresses in Bank 0 RAM are directly usable as DMA physical addresses.

pub mod blk;
pub mod net;

use core::sync::atomic::{fence, Ordering};

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
pub const VIRTIO_MMIO_VERSION_MODERN: u32 = 2;

pub const DEVICE_ID_NET: u32 = 1;
pub const DEVICE_ID_BLK: u32 = 2;

// VirtIO MMIO register offsets (VirtIO 1.2 §4.2.2)
pub const REG_MAGIC_VALUE: usize = 0x000;
pub const REG_VERSION: usize = 0x004;
pub const REG_DEVICE_ID: usize = 0x008;
pub const REG_VENDOR_ID: usize = 0x00C;
pub const REG_DEVICE_FEATURES: usize = 0x010;
pub const REG_DEVICE_FEATURES_SEL: usize = 0x014;
pub const REG_DRIVER_FEATURES: usize = 0x020;
pub const REG_DRIVER_FEATURES_SEL: usize = 0x024;
pub const REG_QUEUE_SEL: usize = 0x030;
pub const REG_QUEUE_NUM_MAX: usize = 0x034;
pub const REG_QUEUE_NUM: usize = 0x038;
pub const REG_QUEUE_READY: usize = 0x044;
pub const REG_QUEUE_NOTIFY: usize = 0x050;
pub const REG_INTERRUPT_STATUS: usize = 0x060;
pub const REG_INTERRUPT_ACK: usize = 0x064;
pub const REG_STATUS: usize = 0x070;
pub const REG_QUEUE_DESC_LOW: usize = 0x080;
pub const REG_QUEUE_DESC_HIGH: usize = 0x084;
pub const REG_QUEUE_DRIVER_LOW: usize = 0x090;
pub const REG_QUEUE_DRIVER_HIGH: usize = 0x094;
pub const REG_QUEUE_DEVICE_LOW: usize = 0x0A0;
pub const REG_QUEUE_DEVICE_HIGH: usize = 0x0A4;
pub const REG_CONFIG: usize = 0x100;

// Device status bits
pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;

// Common feature bits
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

// Descriptor flags
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[repr(C, align(2))]
pub struct VirtqAvail<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [u16; N],
    pub used_event: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VirtqUsedElem {
    pub id: u32,
    pub len: u32,
}

#[repr(C, align(4))]
pub struct VirtqUsed<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [VirtqUsedElem; N],
    pub avail_event: u16,
}

/// Thin volatile MMIO accessor for a single VirtIO MMIO device slot.
#[derive(Clone, Copy)]
pub struct MmioTransport {
    pub base: usize,
}

impl MmioTransport {
    #[inline]
    pub const fn new(base: usize) -> Self {
        Self { base }
    }

    #[inline]
    pub fn read32(&self, offset: usize) -> u32 {
        // SAFETY: `self.base` is a validated VirtIO MMIO slot on QEMU `virt`, and `offset`
        // is a 4-byte-aligned register offset within the 4 KB MMIO region.
        unsafe { core::ptr::read_volatile((self.base + offset) as *const u32) }
    }

    #[inline]
    pub fn write32(&self, offset: usize, val: u32) {
        // SAFETY: `self.base` is a validated VirtIO MMIO slot on QEMU `virt`, and `offset`
        // is a 4-byte-aligned register offset within the 4 KB MMIO region.
        unsafe { core::ptr::write_volatile((self.base + offset) as *mut u32, val) }
    }

    #[inline]
    pub fn read8(&self, offset: usize) -> u8 {
        // SAFETY: `self.base + offset` is within the device configuration space.
        unsafe { core::ptr::read_volatile((self.base + offset) as *const u8) }
    }

    #[inline]
    pub fn read64_config(&self, offset: usize) -> u64 {
        let lo = self.read32(REG_CONFIG + offset) as u64;
        let hi = self.read32(REG_CONFIG + offset + 4) as u64;
        lo | (hi << 32)
    }

    /// Reads the 64-bit device feature bits.
    pub fn read_device_features(&self) -> u64 {
        self.write32(REG_DEVICE_FEATURES_SEL, 0);
        let lo = self.read32(REG_DEVICE_FEATURES) as u64;
        self.write32(REG_DEVICE_FEATURES_SEL, 1);
        let hi = self.read32(REG_DEVICE_FEATURES) as u64;
        lo | (hi << 32)
    }

    /// Writes the 64-bit negotiated driver feature bits.
    pub fn write_driver_features(&self, features: u64) {
        self.write32(REG_DRIVER_FEATURES_SEL, 0);
        self.write32(REG_DRIVER_FEATURES, features as u32);
        self.write32(REG_DRIVER_FEATURES_SEL, 1);
        self.write32(REG_DRIVER_FEATURES, (features >> 32) as u32);
    }

    /// Resets the device and negotiates `wanted_features | VIRTIO_F_VERSION_1`.
    /// Returns the accepted feature bitmask on success.
    pub fn init_features(&self, wanted_features: u64) -> Option<u64> {
        // 1. Reset
        self.write32(REG_STATUS, 0);
        fence(Ordering::SeqCst);

        // 2. Acknowledge + Driver
        self.write32(REG_STATUS, STATUS_ACKNOWLEDGE);
        self.write32(REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        // 3. Negotiate features
        let device_features = self.read_device_features();
        if (device_features & VIRTIO_F_VERSION_1) == 0 {
            return None;
        }
        let negotiated = (device_features & wanted_features) | VIRTIO_F_VERSION_1;
        self.write_driver_features(negotiated);

        // 4. FEATURES_OK
        self.write32(
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        fence(Ordering::SeqCst);
        if (self.read32(REG_STATUS) & STATUS_FEATURES_OK) == 0 {
            return None;
        }
        Some(negotiated)
    }

    /// Programs a split virtqueue's physical addresses and marks it ready.
    pub fn setup_queue(
        &self,
        queue_idx: u32,
        queue_size: u32,
        desc_addr: u64,
        avail_addr: u64,
        used_addr: u64,
    ) -> bool {
        self.write32(REG_QUEUE_SEL, queue_idx);
        if self.read32(REG_QUEUE_READY) != 0 {
            return false;
        }
        let max_num = self.read32(REG_QUEUE_NUM_MAX);
        if max_num == 0 || max_num < queue_size {
            return false;
        }
        self.write32(REG_QUEUE_NUM, queue_size);
        self.write32(REG_QUEUE_DESC_LOW, desc_addr as u32);
        self.write32(REG_QUEUE_DESC_HIGH, (desc_addr >> 32) as u32);
        self.write32(REG_QUEUE_DRIVER_LOW, avail_addr as u32);
        self.write32(REG_QUEUE_DRIVER_HIGH, (avail_addr >> 32) as u32);
        self.write32(REG_QUEUE_DEVICE_LOW, used_addr as u32);
        self.write32(REG_QUEUE_DEVICE_HIGH, (used_addr >> 32) as u32);
        fence(Ordering::SeqCst);
        self.write32(REG_QUEUE_READY, 1);
        fence(Ordering::SeqCst);
        true
    }

    #[inline]
    pub fn mark_driver_ok(&self) {
        let status = self.read32(REG_STATUS);
        self.write32(REG_STATUS, status | STATUS_DRIVER_OK);
        fence(Ordering::SeqCst);
    }

    #[inline]
    pub fn notify_queue(&self, queue_idx: u32) {
        fence(Ordering::SeqCst);
        self.write32(REG_QUEUE_NOTIFY, queue_idx);
    }

    #[inline]
    pub fn ack_interrupts(&self) {
        let isr = self.read32(REG_INTERRUPT_STATUS);
        if isr != 0 {
            self.write32(REG_INTERRUPT_ACK, isr);
        }
    }
}

/// Scans QEMU `virt`'s 8 VirtIO MMIO slots for the first modern v2 device matching `device_id`.
pub fn find_mmio_device(device_id: u32) -> Option<MmioTransport> {
    #[cfg(target_arch = "riscv64")]
    {
        for slot in 0..crate::soc::VIRTIO_MMIO_COUNT {
            let base = crate::soc::VIRTIO_MMIO_BASE + slot * crate::soc::VIRTIO_MMIO_STRIDE;
            let magic = match crate::trap::probe_read_u32(base + REG_MAGIC_VALUE) {
                Some(m) => m,
                None => continue,
            };
            if magic != VIRTIO_MMIO_MAGIC {
                continue;
            }
            let transport = MmioTransport::new(base);
            let version = transport.read32(REG_VERSION);
            let id = transport.read32(REG_DEVICE_ID);
            if version == VIRTIO_MMIO_VERSION_MODERN && id == device_id {
                return Some(transport);
            }
        }
        None
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = device_id;
        None
    }
}
