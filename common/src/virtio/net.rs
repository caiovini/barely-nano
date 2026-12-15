//! VirtIO MMIO v2 Network Device Driver (`virtio-net`)
//!
//! Provides polling-mode Ethernet frame RX/TX over QEMU's `virtio-net-device`
//! (Queue 0 = RX, Queue 1 = TX) with standard 12-byte `virtio_net_hdr_v1` framing.

use alloc::boxed::Box;
use core::sync::atomic::{fence, Ordering};

use super::{
    find_mmio_device, MmioTransport, VirtqAvail, VirtqDesc, VirtqUsed, VirtqUsedElem,
    DEVICE_ID_NET, REG_CONFIG, VIRTQ_DESC_F_WRITE,
};

const QUEUE_SIZE: usize = 256;
const VIRTIO_NET_HDR_SIZE: usize = 12;
const MAX_FRAME_SIZE: usize = 1536;
const BUF_SIZE: usize = VIRTIO_NET_HDR_SIZE + MAX_FRAME_SIZE;

const VIRTIO_NET_F_MAC: u64 = 1 << 5;

pub struct VirtioNetDriver {
    transport: MmioTransport,
    mac: [u8; 6],
    // RX Queue 0
    rx_desc: Box<[VirtqDesc; QUEUE_SIZE]>,
    rx_avail: Box<VirtqAvail<QUEUE_SIZE>>,
    rx_used: Box<VirtqUsed<QUEUE_SIZE>>,
    rx_bufs: Box<[[u8; BUF_SIZE]]>,
    rx_last_used: u16,
    // TX Queue 1
    tx_desc: Box<[VirtqDesc; QUEUE_SIZE]>,
    tx_avail: Box<VirtqAvail<QUEUE_SIZE>>,
    tx_used: Box<VirtqUsed<QUEUE_SIZE>>,
    tx_bufs: Box<[[u8; BUF_SIZE]]>,
    tx_last_used: u16,
    tx_next_desc: u16,
    tx_in_flight: usize,
}

// SAFETY: `VirtioNetDriver` is only accessed through `NET` protected by a `Mutex`.
unsafe impl Send for VirtioNetDriver {}

impl VirtioNetDriver {
    /// Probes QEMU `virt` VirtIO MMIO slots for a `virtio-net` device and initializes RX/TX queues.
    pub fn probe_and_init() -> Option<Self> {
        let transport = find_mmio_device(DEVICE_ID_NET)?;
        let negotiated = transport.init_features(VIRTIO_NET_F_MAC)?;

        let mut mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        if (negotiated & VIRTIO_NET_F_MAC) != 0 {
            for i in 0..6 {
                mac[i] = transport.read8(REG_CONFIG + i);
            }
        }

        let mut rx_desc = Box::new([VirtqDesc::default(); QUEUE_SIZE]);
        let mut rx_avail = Box::new(VirtqAvail {
            flags: 0,
            idx: 0,
            ring: [0u16; QUEUE_SIZE],
            used_event: 0,
        });
        let rx_used = Box::new(VirtqUsed {
            flags: 0,
            idx: 0,
            ring: [VirtqUsedElem::default(); QUEUE_SIZE],
            avail_event: 0,
        });
        let rx_bufs = alloc::vec![[0u8; BUF_SIZE]; QUEUE_SIZE].into_boxed_slice();

        for i in 0..QUEUE_SIZE {
            rx_desc[i] = VirtqDesc {
                addr: rx_bufs[i].as_ptr() as u64,
                len: BUF_SIZE as u32,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            };
            rx_avail.ring[i] = i as u16;
        }
        rx_avail.idx = QUEUE_SIZE as u16;

        let tx_desc = Box::new([VirtqDesc::default(); QUEUE_SIZE]);
        let tx_avail = Box::new(VirtqAvail {
            flags: 0,
            idx: 0,
            ring: [0u16; QUEUE_SIZE],
            used_event: 0,
        });
        let tx_used = Box::new(VirtqUsed {
            flags: 0,
            idx: 0,
            ring: [VirtqUsedElem::default(); QUEUE_SIZE],
            avail_event: 0,
        });
        let tx_bufs = alloc::vec![[0u8; BUF_SIZE]; QUEUE_SIZE].into_boxed_slice();

        if !transport.setup_queue(
            0,
            QUEUE_SIZE as u32,
            rx_desc.as_ptr() as u64,
            (&*rx_avail as *const VirtqAvail<QUEUE_SIZE>) as u64,
            (&*rx_used as *const VirtqUsed<QUEUE_SIZE>) as u64,
        ) {
            return None;
        }

        if !transport.setup_queue(
            1,
            QUEUE_SIZE as u32,
            tx_desc.as_ptr() as u64,
            (&*tx_avail as *const VirtqAvail<QUEUE_SIZE>) as u64,
            (&*tx_used as *const VirtqUsed<QUEUE_SIZE>) as u64,
        ) {
            return None;
        }

        transport.mark_driver_ok();
        // Notify RX queue so QEMU starts delivering frames into the posted buffers
        transport.notify_queue(0);

        tracing::info!(
            "[virtio-net] Initialized at {:#x} MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            transport.base,
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );

        Some(Self {
            transport,
            mac,
            rx_desc,
            rx_avail,
            rx_used,
            rx_bufs,
            rx_last_used: 0,
            tx_desc,
            tx_avail,
            tx_used,
            tx_bufs,
            tx_last_used: 0,
            tx_next_desc: 0,
            tx_in_flight: 0,
        })
    }

    #[inline]
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Drains up to `max_packets` received Ethernet frames from Queue 0 into `out_ring`/`out_lens`,
    /// immediately reposting consumed descriptors back to the RX available ring.
    pub fn receive_batch(
        &mut self,
        out_ring: &mut [[u8; MAX_FRAME_SIZE]],
        out_lens: &mut [u16],
        ring_tail: usize,
        max_packets: usize,
    ) -> usize {
        fence(Ordering::SeqCst);
        let ring_cap = out_ring.len();
        let mut received = 0usize;
        let mut reposted = 0usize;

        while received < max_packets {
            // SAFETY: volatile read observes QEMU's DMA update to `rx_used.idx`.
            let cur_used = unsafe { core::ptr::read_volatile(&self.rx_used.idx) };
            if self.rx_last_used == cur_used {
                break;
            }
            let elem = self.rx_used.ring[(self.rx_last_used as usize) % QUEUE_SIZE];
            self.rx_last_used = self.rx_last_used.wrapping_add(1);

            let desc_id = (elem.id as usize) % QUEUE_SIZE;
            let total_len = elem.len as usize;

            if total_len > VIRTIO_NET_HDR_SIZE {
                let frame_len = (total_len - VIRTIO_NET_HDR_SIZE).min(MAX_FRAME_SIZE);
                let slot = (ring_tail + received) % ring_cap;
                out_ring[slot][..frame_len].copy_from_slice(
                    &self.rx_bufs[desc_id][VIRTIO_NET_HDR_SIZE..VIRTIO_NET_HDR_SIZE + frame_len],
                );
                out_lens[slot] = frame_len as u16;
                received += 1;
            }

            // Repost descriptor to RX available ring
            self.rx_desc[desc_id] = VirtqDesc {
                addr: self.rx_bufs[desc_id].as_ptr() as u64,
                len: BUF_SIZE as u32,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            };
            let avail_idx = self.rx_avail.idx;
            self.rx_avail.ring[(avail_idx as usize) % QUEUE_SIZE] = desc_id as u16;
            fence(Ordering::SeqCst);
            // SAFETY: volatile write publishes the reposted RX descriptor to QEMU.
            unsafe {
                core::ptr::write_volatile(&mut self.rx_avail.idx, avail_idx.wrapping_add(1));
            }
            reposted += 1;
        }

        if reposted > 0 {
            self.transport.notify_queue(0);
            self.transport.ack_interrupts();
        }
        received
    }

    /// Reclaims completed TX descriptors from Queue 1.
    fn reclaim_tx(&mut self) {
        fence(Ordering::SeqCst);
        loop {
            // SAFETY: volatile read observes QEMU's DMA update to `tx_used.idx`.
            let cur_used = unsafe { core::ptr::read_volatile(&self.tx_used.idx) };
            if self.tx_last_used == cur_used {
                break;
            }
            self.tx_last_used = self.tx_last_used.wrapping_add(1);
            self.tx_in_flight = self.tx_in_flight.saturating_sub(1);
        }
    }

    /// Transmits a single Ethernet frame over TX Queue 1.
    pub fn transmit_frame(&mut self, frame: &[u8]) -> bool {
        if frame.is_empty() || frame.len() > MAX_FRAME_SIZE {
            return false;
        }
        self.reclaim_tx();
        if self.tx_in_flight >= QUEUE_SIZE - 1 {
            // Spin briefly to let QEMU drain one TX descriptor
            for _ in 0..10_000 {
                self.reclaim_tx();
                if self.tx_in_flight < QUEUE_SIZE - 1 {
                    break;
                }
                core::hint::spin_loop();
            }
            if self.tx_in_flight >= QUEUE_SIZE - 1 {
                return false;
            }
        }

        let desc_id = self.tx_next_desc as usize;
        self.tx_next_desc = ((desc_id + 1) % QUEUE_SIZE) as u16;

        // Zero 12-byte virtio_net_hdr_v1 and copy frame payload
        self.tx_bufs[desc_id][..VIRTIO_NET_HDR_SIZE].fill(0);
        self.tx_bufs[desc_id][VIRTIO_NET_HDR_SIZE..VIRTIO_NET_HDR_SIZE + frame.len()]
            .copy_from_slice(frame);

        self.tx_desc[desc_id] = VirtqDesc {
            addr: self.tx_bufs[desc_id].as_ptr() as u64,
            len: (VIRTIO_NET_HDR_SIZE + frame.len()) as u32,
            flags: 0,
            next: 0,
        };

        let avail_idx = self.tx_avail.idx;
        self.tx_avail.ring[(avail_idx as usize) % QUEUE_SIZE] = desc_id as u16;
        fence(Ordering::SeqCst);
        // SAFETY: volatile write publishes the TX descriptor to QEMU.
        unsafe {
            core::ptr::write_volatile(&mut self.tx_avail.idx, avail_idx.wrapping_add(1));
        }
        self.tx_in_flight += 1;

        self.transport.notify_queue(1);
        true
    }
}
