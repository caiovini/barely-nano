//! VirtIO MMIO v2 Block Device Driver (`virtio-blk`)
//!
//! Provides synchronous 512-byte sector and 4 KB block I/O over QEMU's `virtio-blk-device`,
//! backed by a host disk image file (`-drive file=qemu-ledger.img,format=raw,id=hd0`).

use alloc::boxed::Box;
use core::sync::atomic::{fence, AtomicU64, Ordering};

use super::{
    find_mmio_device, MmioTransport, VirtqAvail, VirtqDesc, VirtqUsed, VirtqUsedElem,
    DEVICE_ID_BLK, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE,
};

const QUEUE_SIZE: usize = 16;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_S_OK: u8 = 0;

/// Device I/O profiler counters (in CLINT ticks & counts) for `/api/metrics` and monitor logs:
/// `[0] = read_calls, [1] = read_sectors, [2] = read_setup_ticks, [3] = read_dma_ticks,
///  [4] = write_calls, [5] = write_sectors, [6] = write_setup_ticks, [7] = write_dma_ticks`
pub static DEV_IO_PROF: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtioBlkReqHeader {
    req_type: u32,
    reserved: u32,
    sector: u64,
}

pub struct VirtioBlkDevice {
    transport: MmioTransport,
    capacity_sectors: u64,
    desc: Box<[VirtqDesc; QUEUE_SIZE]>,
    avail: Box<VirtqAvail<QUEUE_SIZE>>,
    used: Box<VirtqUsed<QUEUE_SIZE>>,
    req_hdr: Box<VirtioBlkReqHeader>,
    req_status: Box<u8>,
    last_used_idx: u16,
}

// SAFETY: `VirtioBlkDevice` is only accessed through `StorageContext` protected by a `Mutex`.
unsafe impl Send for VirtioBlkDevice {}

impl VirtioBlkDevice {
    /// Probes QEMU `virt` VirtIO MMIO slots for a `virtio-blk` device and initializes Queue 0.
    pub fn probe_and_init() -> Option<Self> {
        let transport = find_mmio_device(DEVICE_ID_BLK)?;
        let _features = transport.init_features(0)?;

        let capacity_sectors = transport.read64_config(0);
        if capacity_sectors == 0 {
            return None;
        }

        let desc = Box::new([VirtqDesc::default(); QUEUE_SIZE]);
        let avail = Box::new(VirtqAvail {
            flags: 0,
            idx: 0,
            ring: [0u16; QUEUE_SIZE],
            used_event: 0,
        });
        let used = Box::new(VirtqUsed {
            flags: 0,
            idx: 0,
            ring: [VirtqUsedElem::default(); QUEUE_SIZE],
            avail_event: 0,
        });

        let desc_addr = desc.as_ptr() as u64;
        let avail_addr = (&*avail as *const VirtqAvail<QUEUE_SIZE>) as u64;
        let used_addr = (&*used as *const VirtqUsed<QUEUE_SIZE>) as u64;

        if !transport.setup_queue(0, QUEUE_SIZE as u32, desc_addr, avail_addr, used_addr) {
            return None;
        }
        transport.mark_driver_ok();

        tracing::info!(
            "[virtio-blk] Initialized at {:#x}: {} sectors ({} MB)",
            transport.base,
            capacity_sectors,
            (capacity_sectors * 512) / (1024 * 1024)
        );

        Some(Self {
            transport,
            capacity_sectors,
            desc,
            avail,
            used,
            req_hdr: Box::new(VirtioBlkReqHeader::default()),
            req_status: Box::new(0xFF),
            last_used_idx: 0,
        })
    }

    #[inline]
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Reads `buf.len() / 512` sectors starting at `lba` into `buf`.
    pub fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), ()> {
        if buf.is_empty() || (buf.len() % 512) != 0 {
            return Err(());
        }
        let sectors = (buf.len() / 512) as u64;
        if lba.saturating_add(sectors) > self.capacity_sectors {
            return Err(());
        }

        let t0 = crate::clint::mtime();
        let res = self.do_io(VIRTIO_BLK_T_IN, lba, buf.as_mut_ptr() as u64, buf.len() as u32);
        let dt = crate::clint::mtime().saturating_sub(t0);
        DEV_IO_PROF[0].fetch_add(1, Ordering::Relaxed);
        DEV_IO_PROF[1].fetch_add(sectors, Ordering::Relaxed);
        DEV_IO_PROF[3].fetch_add(dt, Ordering::Relaxed);
        res
    }

    /// Writes `buf.len() / 512` sectors starting at `lba` from `buf`.
    pub fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), ()> {
        if buf.is_empty() || (buf.len() % 512) != 0 {
            return Err(());
        }
        let sectors = (buf.len() / 512) as u64;
        if lba.saturating_add(sectors) > self.capacity_sectors {
            return Err(());
        }

        let t0 = crate::clint::mtime();
        let res = self.do_io(VIRTIO_BLK_T_OUT, lba, buf.as_ptr() as u64, buf.len() as u32);
        let dt = crate::clint::mtime().saturating_sub(t0);
        DEV_IO_PROF[4].fetch_add(1, Ordering::Relaxed);
        DEV_IO_PROF[5].fetch_add(sectors, Ordering::Relaxed);
        DEV_IO_PROF[7].fetch_add(dt, Ordering::Relaxed);
        res
    }

    fn do_io(&mut self, req_type: u32, sector: u64, data_addr: u64, data_len: u32) -> Result<(), ()> {
        self.req_hdr.req_type = req_type;
        self.req_hdr.reserved = 0;
        self.req_hdr.sector = sector;
        *self.req_status = 0xFF;

        let hdr_addr = (&*self.req_hdr as *const VirtioBlkReqHeader) as u64;
        let status_addr = (&*self.req_status as *const u8) as u64;

        // Descriptor 0: Request header (device-readable)
        self.desc[0] = VirtqDesc {
            addr: hdr_addr,
            len: core::mem::size_of::<VirtioBlkReqHeader>() as u32,
            flags: VIRTQ_DESC_F_NEXT,
            next: 1,
        };

        // Descriptor 1: Data buffer (device-writable on read, device-readable on write)
        self.desc[1] = VirtqDesc {
            addr: data_addr,
            len: data_len,
            flags: VIRTQ_DESC_F_NEXT
                | if req_type == VIRTIO_BLK_T_IN {
                    VIRTQ_DESC_F_WRITE
                } else {
                    0
                },
            next: 2,
        };

        // Descriptor 2: 1-byte status (device-writable)
        self.desc[2] = VirtqDesc {
            addr: status_addr,
            len: 1,
            flags: VIRTQ_DESC_F_WRITE,
            next: 0,
        };

        let avail_idx = self.avail.idx;
        self.avail.ring[(avail_idx as usize) % QUEUE_SIZE] = 0;
        fence(Ordering::SeqCst);
        // SAFETY: volatile write ensures the device observes the updated available ring index.
        unsafe {
            core::ptr::write_volatile(&mut self.avail.idx, avail_idx.wrapping_add(1));
        }

        self.transport.notify_queue(0);

        // Poll used ring until device completes the request
        let expected_used = self.last_used_idx.wrapping_add(1);
        loop {
            // SAFETY: volatile read observes the device's DMA write to `used.idx`.
            let cur_used = unsafe { core::ptr::read_volatile(&self.used.idx) };
            if cur_used == expected_used {
                break;
            }
            core::hint::spin_loop();
        }
        fence(Ordering::SeqCst);
        self.last_used_idx = expected_used;
        self.transport.ack_interrupts();

        // SAFETY: volatile read observes the device's status byte write.
        let status = unsafe { core::ptr::read_volatile(&*self.req_status) };
        if status == VIRTIO_BLK_S_OK {
            Ok(())
        } else {
            Err(())
        }
    }
}
