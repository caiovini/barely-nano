use smoltcp::phy::{Device, DeviceCapabilities, RxToken, TxToken};
use smoltcp::time::Instant;
use crate::uboot;

pub const RX_RING_SIZE: usize = 2048;
pub const TX_RING_SIZE: usize = 2048;
pub const PACKET_BUF_SIZE: usize = 1536;

pub struct UbootNetDevice {
    info: uboot::DeviceInfo,
    rx_ring: alloc::boxed::Box<[[u8; PACKET_BUF_SIZE]]>,
    rx_lens: alloc::boxed::Box<[u16]>,
    rx_head: usize,
    rx_tail: usize,
    rx_count: usize,
    rx_budget: usize,
    tx_ring: alloc::boxed::Box<[[u8; PACKET_BUF_SIZE]]>,
    tx_lens: alloc::boxed::Box<[u16]>,
    tx_head: usize,
    tx_tail: usize,
    tx_count: usize,
    /// Latest global unicast `/64` prefix (`2000::/3`) sniffed from an ICMPv6 Router Advertisement
    /// `(prefix_hi8, router_link_local_16, router_lifetime_secs)`.
    /// Works around `smoltcp 0.13.0` only retaining a single `NdiscPrefixInformation` option per RA
    /// when a router advertises both a global prefix (`2xxx::/64`) and a ULA prefix (`fdxx::/64`).
    ra_global_prefix: Option<([u8; 8], [u8; 16], u16)>,
}

/// Parses an Ethernet + IPv6 + ICMPv6 Router Advertisement frame and returns the first
/// autonomous global unicast `/64` prefix (`2000::/3`) along with the router's link-local
/// source IPv6 address and router lifetime.
pub(crate) fn parse_ra_global_prefix(frame: &[u8]) -> Option<([u8; 8], [u8; 16], u16)> {
    // 14 (Ethernet) + 40 (IPv6) + 16 (ICMPv6 RA header) = 70 bytes minimum
    if frame.len() < 70 {
        return None;
    }
    // EtherType 0x86DD (IPv6), Next Header 58 (ICMPv6), Hop Limit 255, Type 134 (RA), Code 0
    if frame[12] != 0x86
        || frame[13] != 0xDD
        || frame[20] != 58
        || frame[21] != 255
        || frame[54] != 134
        || frame[55] != 0
    {
        return None;
    }
    // Router source address must be link-local (`fe80::/10`)
    if frame[22] != 0xfe || (frame[23] & 0xc0) != 0x80 {
        return None;
    }
    let mut router_ll = [0u8; 16];
    router_ll.copy_from_slice(&frame[22..38]);
    let router_lifetime = u16::from_be_bytes([frame[60], frame[61]]);

    let mut off = 70usize;
    while off + 2 <= frame.len() {
        let opt_type = frame[off];
        let opt_len_bytes = (frame[off + 1] as usize) * 8;
        if opt_len_bytes == 0 || off + opt_len_bytes > frame.len() {
            break;
        }
        // Option Type 3 = Prefix Information Option (32 bytes)
        if opt_type == 3 && opt_len_bytes >= 32 {
            let prefix_len = frame[off + 2];
            let flags = frame[off + 3];
            let valid_lifetime = u32::from_be_bytes([
                frame[off + 4],
                frame[off + 5],
                frame[off + 6],
                frame[off + 7],
            ]);
            // Autonomous (A = 0x40), /64 prefix, non-zero valid lifetime, global unicast (2000::/3)
            if prefix_len == 64
                && (flags & 0x40) != 0
                && valid_lifetime > 0
                && (frame[off + 16] & 0xe0) == 0x20
            {
                let mut prefix = [0u8; 8];
                prefix.copy_from_slice(&frame[off + 16..off + 24]);
                return Some((prefix, router_ll, router_lifetime));
            }
        }
        off += opt_len_bytes;
    }
    None
}

impl UbootNetDevice {
    pub fn new(info: uboot::DeviceInfo) -> Self {
        Self {
            info,
            rx_ring: alloc::vec![[0u8; PACKET_BUF_SIZE]; RX_RING_SIZE].into_boxed_slice(),
            rx_lens: alloc::vec![0u16; RX_RING_SIZE].into_boxed_slice(),
            rx_head: 0,
            rx_tail: 0,
            rx_count: 0,
            rx_budget: 256,
            tx_ring: alloc::vec![[0u8; PACKET_BUF_SIZE]; TX_RING_SIZE].into_boxed_slice(),
            tx_lens: alloc::vec![0u16; TX_RING_SIZE].into_boxed_slice(),
            tx_head: 0,
            tx_tail: 0,
            tx_count: 0,
            ra_global_prefix: None,
        }
    }

    pub fn take_ra_global_prefix(&mut self) -> Option<([u8; 8], [u8; 16], u16)> {
        self.ra_global_prefix.take()
    }

    /// Refills the 2048-slot DRAM RX ring from U-Boot's hardware DMA descriptors on every poll
    /// cycle (so hardware DMA descriptors are recycled immediately even during multi-peer TCP
    /// bursts) while bounding per-poll `smoltcp` work to `budget`.
    pub fn begin_poll(&mut self, budget: usize) {
        self.rx_budget = budget;
        let free_slots = (RX_RING_SIZE - self.rx_count).min(256);
        if free_slots > 0 {
            let received = uboot::eth_receive_batch(
                &self.info,
                &mut self.rx_ring,
                &mut self.rx_lens,
                self.rx_tail,
                free_slots,
            );
            if received > 0 {
                self.rx_tail = (self.rx_tail + received) % RX_RING_SIZE;
                self.rx_count += received;
            }
        }
    }

    /// Flushes all queued TX frames from the 2048-slot DRAM TX ring to U-Boot in a single batch.
    pub fn flush_tx(&mut self) {
        if self.tx_count > 0 {
            let sent = uboot::eth_send_batch(
                &self.info,
                &self.tx_ring,
                &self.tx_lens,
                self.tx_head,
                self.tx_count,
            );
            self.tx_head = (self.tx_head + sent) % TX_RING_SIZE;
            self.tx_count -= sent;
        }
    }
}

impl Device for UbootNetDevice {
    type RxToken<'a> = UbootRxToken<'a> where Self: 'a;
    type TxToken<'a> = UbootTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.rx_budget == 0 {
            return None;
        }

        if self.rx_count > 0 {
            self.rx_budget -= 1;
            let head = self.rx_head;
            let len = self.rx_lens[head] as usize;
            self.rx_head = (self.rx_head + 1) % RX_RING_SIZE;
            self.rx_count -= 1;

            let frame = &self.rx_ring[head][..len];
            if len >= 70
                && frame[12] == 0x86
                && frame[13] == 0xDD
                && frame[20] == 58
                && frame[54] == 134
            {
                if let Some(ra) = parse_ra_global_prefix(frame) {
                    self.ra_global_prefix = Some(ra);
                }
            }
            let rx = UbootRxToken { buf: frame };
            let tx = UbootTxToken {
                info: &self.info,
                tx_ring: &mut self.tx_ring,
                tx_lens: &mut self.tx_lens,
                tx_tail: &mut self.tx_tail,
                tx_count: &mut self.tx_count,
            };
            Some((rx, tx))
        } else {
            None
        }
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx_count >= TX_RING_SIZE {
            self.flush_tx();
        }
        Some(UbootTxToken {
            info: &self.info,
            tx_ring: &mut self.tx_ring,
            tx_lens: &mut self.tx_lens,
            tx_tail: &mut self.tx_tail,
            tx_count: &mut self.tx_count,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = 1500;
        caps.max_burst_size = Some(RX_RING_SIZE);
        caps.medium = smoltcp::phy::Medium::Ethernet;
        caps.checksum.ipv4 = smoltcp::phy::Checksum::Tx;
        caps.checksum.tcp = smoltcp::phy::Checksum::Tx;
        caps.checksum.udp = smoltcp::phy::Checksum::Tx;
        caps.checksum.icmpv4 = smoltcp::phy::Checksum::Tx;
        caps
    }
}

pub struct UbootRxToken<'a> {
    buf: &'a [u8],
}

impl<'a> RxToken for UbootRxToken<'a> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.buf)
    }
}

pub struct UbootTxToken<'a> {
    info: &'a uboot::DeviceInfo,
    tx_ring: &'a mut [[u8; PACKET_BUF_SIZE]],
    tx_lens: &'a mut [u16],
    tx_tail: &'a mut usize,
    tx_count: &'a mut usize,
}

impl<'a> TxToken for UbootTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        if *self.tx_count < TX_RING_SIZE && len <= PACKET_BUF_SIZE {
            let idx = *self.tx_tail;
            let slot = &mut self.tx_ring[idx];
            let res = f(&mut slot[..len]);
            let transmit_len = core::cmp::max(len, 60).min(PACKET_BUF_SIZE);
            if transmit_len > len {
                slot[len..transmit_len].fill(0);
            }
            self.tx_lens[idx] = transmit_len as u16;
            *self.tx_tail = (idx + 1) % TX_RING_SIZE;
            *self.tx_count += 1;
            res
        } else {
            let mut fallback = [0u8; 2048];
            let res = f(&mut fallback[..len]);
            let transmit_len = core::cmp::max(len, 60);
            let _ = uboot::eth_send(self.info, &fallback[..transmit_len]);
            res
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_ra_global_prefix;

    #[test]
    fn parse_ra_extracts_global_prefix_when_ula_follows() {
        // 14 (Eth) + 40 (IPv6) + 16 (RA hdr) + 32 (PIO global) + 32 (PIO ULA) = 134 bytes
        let mut frame = [0u8; 134];
        frame[12] = 0x86;
        frame[13] = 0xDD;
        frame[20] = 58; // ICMPv6
        frame[21] = 255; // Hop limit
        // Router link-local source: fe80::1
        frame[22] = 0xfe;
        frame[23] = 0x80;
        frame[37] = 0x01;
        // ICMPv6 RA (type 134, code 0), router lifetime = 1800s
        frame[54] = 134;
        frame[55] = 0;
        frame[60..62].copy_from_slice(&1800u16.to_be_bytes());
        // Option 1: Global PIO 2a0d:3341:b301:b810::/64
        frame[70] = 3; // PIO
        frame[71] = 4; // 32 bytes
        frame[72] = 64; // /64
        frame[73] = 0xc0; // L + A flags
        frame[74..78].copy_from_slice(&300u32.to_be_bytes());
        let global_prefix = [0x2a, 0x0d, 0x33, 0x41, 0xb3, 0x01, 0xb8, 0x10];
        frame[86..94].copy_from_slice(&global_prefix);
        // Option 2: ULA PIO fd01:dfe3:60fc:10::/64
        frame[102] = 3;
        frame[103] = 4;
        frame[104] = 64;
        frame[105] = 0xc0;
        frame[106..110].copy_from_slice(&5400u32.to_be_bytes());
        frame[118..126].copy_from_slice(&[0xfd, 0x01, 0xdf, 0xe3, 0x60, 0xfc, 0x00, 0x10]);

        let (prefix, router_ll, lifetime) = parse_ra_global_prefix(&frame).expect("must parse global PIO");
        assert_eq!(prefix, global_prefix);
        assert_eq!(router_ll[0], 0xfe);
        assert_eq!(router_ll[1], 0x80);
        assert_eq!(router_ll[15], 0x01);
        assert_eq!(lifetime, 1800);
    }
}
