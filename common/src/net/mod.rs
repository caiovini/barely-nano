pub mod device;
pub mod async_tcp;
pub use async_tcp::AsyncTcpStream;

use crate::net::device::UbootNetDevice;
use crate::uboot;
use spin::Mutex;

pub static NET: Mutex<Option<NetworkContext<'static>>> = Mutex::new(None);
pub static HART1_WANTS_NET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static NET_WORKERS_WAITING: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[inline]
pub fn lock_net_worker() -> spin::MutexGuard<'static, Option<NetworkContext<'static>>> {
    NET_WORKERS_WAITING.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    while HART1_WANTS_NET.load(core::sync::atomic::Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let guard = NET.lock();
    NET_WORKERS_WAITING.fetch_sub(1, core::sync::atomic::Ordering::Release);
    guard
}

#[derive(Clone, Copy, Debug)]
pub struct BareMetalNetConfig {
    pub mac: [u8; 6],
    pub ipv4: [u8; 4],
    pub prefix_len: u8,
    pub gateway: [u8; 4],
    pub dns_server: [u8; 4],
    pub peering_port: u16,
    pub rpc_port: u16,
    pub rpc_enable: bool,
    pub rpc_enable_control: bool,
    pub dashboard_port: u16,
    pub dashboard_enable: bool,
    pub dashboard_wallet_enabled: bool,
    pub dashboard_pos_enable: bool,
}

impl Default for BareMetalNetConfig {
    fn default() -> Self {
        Self {
            mac: [0xc0, 0x74, 0x2b, 0xf9, 0x15, 0xec],
            ipv4: [192, 168, 0, 200],
            prefix_len: 24,
            gateway: [192, 168, 0, 1],
            dns_server: [1, 1, 1, 1],
            peering_port: 7075,
            rpc_port: 7076,
            rpc_enable: true,
            rpc_enable_control: true,
            dashboard_port: 7080,
            dashboard_enable: true,
            dashboard_wallet_enabled: true,
            dashboard_pos_enable: true,
        }
    }
}

pub static NET_CONFIG: Mutex<BareMetalNetConfig> = Mutex::new(BareMetalNetConfig {
    mac: [0xc0, 0x74, 0x2b, 0xf9, 0x15, 0xec],
    ipv4: [192, 168, 0, 200],
    prefix_len: 24,
    gateway: [192, 168, 0, 1],
    dns_server: [1, 1, 1, 1],
    peering_port: 7075,
    rpc_port: 7076,
    rpc_enable: true,
    rpc_enable_control: true,
    dashboard_port: 7080,
    dashboard_enable: true,
    dashboard_wallet_enabled: true,
    dashboard_pos_enable: true,
});

pub fn set_net_config(cfg: BareMetalNetConfig) {
    *NET_CONFIG.lock() = cfg;
}

pub fn get_net_config() -> BareMetalNetConfig {
    *NET_CONFIG.lock()
}

extern crate alloc;
use alloc::vec;
use smoltcp::iface::{Config, Interface, SocketSet, PollResult};
use smoltcp::phy::Device;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use smoltcp::socket::icmp::{Socket as IcmpSocket, PacketBuffer as IcmpPacketBuffer};
use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer as TcpSocketBuffer};
use smoltcp::socket::dns::{Socket as DnsSocket};
use smoltcp::time::Instant;

pub enum NetDevice {
    Uboot(device::UbootNetDevice),
}

impl smoltcp::phy::Device for NetDevice {
    type RxToken<'b> = NetRxToken<'b> where Self: 'b;
    type TxToken<'b> = NetTxToken<'b> where Self: 'b;

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        match self {
            NetDevice::Uboot(d) => {
                let (rx, tx) = d.receive(timestamp)?;
                Some((NetRxToken::Uboot(rx), NetTxToken::Uboot(tx)))
            }
        }
    }

    fn transmit(&mut self, timestamp: Instant) -> Option<Self::TxToken<'_>> {
        match self {
            NetDevice::Uboot(d) => Some(NetTxToken::Uboot(d.transmit(timestamp)?)),
        }
    }

    fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities {
        match self {
            NetDevice::Uboot(d) => d.capabilities(),
        }
    }
}

pub enum NetRxToken<'a> {
    Uboot(device::UbootRxToken<'a>),
}

impl<'a> smoltcp::phy::RxToken for NetRxToken<'a> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        match self {
            NetRxToken::Uboot(t) => t.consume(f),
        }
    }
}

pub enum NetTxToken<'b> {
    Uboot(device::UbootTxToken<'b>),
}

impl<'b> smoltcp::phy::TxToken for NetTxToken<'b> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        match self {
            NetTxToken::Uboot(t) => t.consume(len, f),
        }
    }
}

pub const DASHBOARD_SOCKET_COUNT: usize = 6;
pub const RPC_SOCKET_COUNT: usize = 8;

pub struct NetworkContext<'a> {
    pub iface: Interface,
    pub device: NetDevice,
    pub sockets: SocketSet<'a>,
    pub tcp_handle: smoltcp::iface::SocketHandle,
    pub icmp_handle: smoltcp::iface::SocketHandle,
    pub dns_handle: smoltcp::iface::SocketHandle,
    pub peering_handle: smoltcp::iface::SocketHandle,
    pub udp_handle: smoltcp::iface::SocketHandle,
    pub rpc_handles: [smoltcp::iface::SocketHandle; RPC_SOCKET_COUNT],
    pub dashboard_handles: [smoltcp::iface::SocketHandle; DASHBOARD_SOCKET_COUNT],
    pub sockets_to_drop: alloc::vec::Vec<smoltcp::iface::SocketHandle>,
    eui64: [u8; 8],
    ipv6_logged: bool,
}

impl<'a> NetworkContext<'a> {
    /// Returns the first global unicast IPv6 address (`2000::/3`) acquired via SLAAC, if any.
    pub fn global_ipv6_addr(&self) -> Option<smoltcp::wire::Ipv6Address> {
        for cidr in self.iface.ip_addrs() {
            if let IpCidr::Ipv6(v6) = cidr {
                let b = v6.address().octets();
                if (b[0] & 0xe0) == 0x20 {
                    return Some(v6.address());
                }
            }
        }
        None
    }

    /// Returns `true` once SLAAC has configured both a global unicast IPv6 address (`2000::/3`)
    /// and an IPv6 default route.
    pub fn has_global_ipv6(&self) -> bool {
        self.global_ipv6_addr().is_some()
            && self.iface.routes().get_default_ipv6_route().is_some()
    }
    pub fn accept_peering(&mut self) -> Option<smoltcp::iface::SocketHandle> {
        use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer as TcpSocketBuffer, State as TcpState};
        let is_established = {
            let socket = self.sockets.get::<TcpSocket>(self.peering_handle);
            socket.is_active() && socket.state() == TcpState::Established
        };

        if is_established {
            let established_socket = self.sockets.remove(self.peering_handle);
            let peering_port = NET_CONFIG.lock().peering_port;
            
            let tcp_rx_buffer = TcpSocketBuffer::new(alloc::vec![0; 131072]);
            let tcp_tx_buffer = TcpSocketBuffer::new(alloc::vec![0; 65535]);
            let mut new_listener = TcpSocket::new(tcp_rx_buffer, tcp_tx_buffer);
            let _ = new_listener.listen(peering_port);
            self.peering_handle = self.sockets.add(new_listener);
            
            Some(self.sockets.add(established_socket))
        } else {
            let socket = self.sockets.get_mut::<TcpSocket>(self.peering_handle);
            if !matches!(socket.state(), TcpState::Listen | TcpState::SynReceived) {
                // Recover from CloseWait / FinWait* / TimeWait / Closed so a fast-closing
                // peer can never wedge the peering listener permanently.
                socket.abort();
                let peering_port = NET_CONFIG.lock().peering_port;
                let _ = socket.listen(peering_port);
            }
            None
        }
    }

    pub fn poll(&mut self, mtime: u64) -> bool {
        let timestamp = Instant::from_micros((mtime as u128 * 1_000_000 / crate::clint::FREQ as u128) as i64);

        match &mut self.device {
            NetDevice::Uboot(d) => d.begin_poll(256),
        }
        let progress = !matches!(
            self.iface.poll(timestamp, &mut self.device, &mut self.sockets),
            PollResult::None
        );
        match &mut self.device {
            NetDevice::Uboot(d) => d.flush_tx(),
        }

        // Apply any global unicast /64 prefix sniffed from multi-PIO Router Advertisements
        // (works around smoltcp 0.13.0 retaining only the last PIO when global + ULA coexist).
        let ra_global = match &mut self.device {
            NetDevice::Uboot(d) => d.take_ra_global_prefix(),
        };
        if let Some((prefix8, router_ll, router_lifetime)) = ra_global {
            let mut octets = [0u8; 16];
            octets[..8].copy_from_slice(&prefix8);
            octets[8..16].copy_from_slice(&self.eui64);
            let global_v6 = smoltcp::wire::Ipv6Address::from_octets(octets);
            let target_cidr = IpCidr::new(IpAddress::Ipv6(global_v6), 64);
            if !self.iface.ip_addrs().contains(&target_cidr) {
                self.iface.update_ip_addrs(|addrs| {
                    // Replace any previous global unicast (2000::/3) address on prefix rotation.
                    addrs.retain(|c| match c {
                        IpCidr::Ipv6(v6) => (v6.address().octets()[0] & 0xe0) != 0x20,
                        _ => true,
                    });
                    let _ = addrs.push(target_cidr);
                });
                self.ipv6_logged = false;
            }
            if router_lifetime > 0 && self.iface.routes().get_default_ipv6_route().is_none() {
                let gw = smoltcp::wire::Ipv6Address::from_octets(router_ll);
                let _ = self.iface.routes_mut().add_default_ipv6_route(gw);
            }
        }

        let mut i = 0;
        while i < self.sockets_to_drop.len() {
            let handle = self.sockets_to_drop[i];
            let is_closed = {
                let socket = self.sockets.get::<smoltcp::socket::tcp::Socket>(handle);
                socket.state() == smoltcp::socket::tcp::State::Closed
            };
            if is_closed {
                self.sockets.remove(handle);
                self.sockets_to_drop.swap_remove(i);
            } else {
                i += 1;
            }
        }
        
        if !self.ipv6_logged {
            if let Some(v6) = self.global_ipv6_addr() {
                if self.has_global_ipv6() {
                    self.ipv6_logged = true;
                    tracing::info!("[net] IPv6 SLAAC global address: {}", v6);
                }
            }
        }

        progress
    }

    pub fn ping(&mut self, target: Ipv4Address) {
        use smoltcp::socket::icmp::Socket as IcmpSocket;
        use smoltcp::wire::{Icmpv4Packet, Icmpv4Repr};
        
        let socket = self.sockets.get_mut::<IcmpSocket>(self.icmp_handle);
        if socket.can_send() {
            let mut buffer = [0u8; 8];
            let icmp_repr = Icmpv4Repr::EchoRequest {
                ident: 0x1234,
                seq_no: 1,
                data: &[],
            };
            let mut icmp_packet = Icmpv4Packet::new_unchecked(&mut buffer);
            icmp_repr.emit(&mut icmp_packet, &self.device.capabilities().checksum);
            
            let _ = socket.send_slice(&buffer, target.into());
        }
    }

    pub fn create_tcp_socket(&mut self) -> smoltcp::iface::SocketHandle {
        let tcp_rx_buffer = TcpSocketBuffer::new(alloc::vec![0; 131072]);
        let tcp_tx_buffer = TcpSocketBuffer::new(alloc::vec![0; 65535]);
        let tcp_socket = TcpSocket::new(tcp_rx_buffer, tcp_tx_buffer);
        self.sockets.add(tcp_socket)
    }

    pub fn remove_tcp_socket(&mut self, handle: smoltcp::iface::SocketHandle) {
        self.sockets.remove(handle);
    }

    pub fn create_udp_socket(&mut self) -> smoltcp::iface::SocketHandle {
        use smoltcp::socket::udp::{Socket as UdpSocket, PacketBuffer as UdpPacketBuffer, PacketMetadata as UdpPacketMetadata};
        let udp_rx_buffer = UdpPacketBuffer::new(vec![UdpPacketMetadata::EMPTY; 4], vec![0; 1024]);
        let udp_tx_buffer = UdpPacketBuffer::new(vec![UdpPacketMetadata::EMPTY; 4], vec![0; 1024]);
        let udp_socket = UdpSocket::new(udp_rx_buffer, udp_tx_buffer);
        self.sockets.add(udp_socket)
    }
}

async fn resolve_once(name: &str, timeout: core::time::Duration) -> Result<alloc::vec::Vec<IpAddress>, ()> {
    use core::future::{poll_fn, Future};
    use core::task::Poll;

    let handle = {
        if let Some(ref mut ctx) = *lock_net_worker() {
            let dns_socket = ctx.sockets.get_mut::<DnsSocket>(ctx.dns_handle);
            dns_socket
                .start_query(ctx.iface.context(), name, smoltcp::wire::DnsQueryType::A)
                .map_err(|_| ())?
        } else {
            return Err(());
        }
    };

    struct QueryGuard {
        handle: smoltcp::socket::dns::QueryHandle,
        done: alloc::sync::Arc<core::sync::atomic::AtomicBool>,
    }

    impl Drop for QueryGuard {
        fn drop(&mut self) {
            if !self.done.load(core::sync::atomic::Ordering::SeqCst) {
                if let Some(ref mut ctx) = *lock_net_worker() {
                    let dns_socket = ctx.sockets.get_mut::<DnsSocket>(ctx.dns_handle);
                    dns_socket.cancel_query(self.handle);
                }
            }
        }
    }

    let done = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
    let _guard = QueryGuard { handle, done: done.clone() };
    let mut timeout_fut = core::pin::pin!(crate::async_rt::sleep(timeout));

    poll_fn(move |cx| {
        if let Poll::Ready(()) = timeout_fut.as_mut().poll(cx) {
            return Poll::Ready(Err(()));
        }

        if let Some(ref mut ctx) = *lock_net_worker() {
            let dns_socket = ctx.sockets.get_mut::<DnsSocket>(ctx.dns_handle);
            match dns_socket.get_query_result(handle) {
                Err(smoltcp::socket::dns::GetQueryResultError::Pending) => {
                    dns_socket.register_query_waker(handle, cx.waker());
                    Poll::Pending
                }
                Ok(addrs) => {
                    done.store(true, core::sync::atomic::Ordering::SeqCst);
                    Poll::Ready(Ok(addrs.to_vec()))
                }
                Err(_) => {
                    done.store(true, core::sync::atomic::Ordering::SeqCst);
                    Poll::Ready(Err(()))
                }
            }
        } else {
            done.store(true, core::sync::atomic::Ordering::SeqCst);
            Poll::Ready(Err(()))
        }
    })
    .await
}

pub async fn resolve(name: &str) -> Result<alloc::vec::Vec<IpAddress>, ()> {
    if let Ok(addrs) = resolve_once(name, core::time::Duration::from_secs(3)).await {
        return Ok(addrs);
    }

    // Fallback to public DNS (1.1.1.1) if the configured LAN resolver is unreachable (e.g. direct
    // host-to-board Ethernet link where the LAN router drops non-subnet UDP DNS queries).
    let cfg_dns = get_net_config().dns_server;
    if cfg_dns != [1, 1, 1, 1] {
        if let Some(ref mut ctx) = *lock_net_worker() {
            let dns_socket = ctx.sockets.get_mut::<DnsSocket>(ctx.dns_handle);
            dns_socket.update_servers(&[smoltcp::wire::Ipv4Address::new(1, 1, 1, 1).into()]);
        }
        return resolve_once(name, core::time::Duration::from_secs(3)).await;
    }

    Err(())
}

pub fn initialize_net() {
    if let Some(ctx) = init_uboot_net() {
        *NET.lock() = Some(ctx);
    }
}

pub fn init_uboot_net<'a>() -> Option<NetworkContext<'a>> {
    tracing::debug!("[net] Scanning U-Boot devices for Network Interface...");

    let mut net_info = None;
    let mut last_info = None;
    let mut max_devices = 16;
    while max_devices > 0 {
        if let Some(info) = uboot::dev_enum(last_info.as_ref()) {
            if info.type_ == uboot::DEV_TYP_NET {
                net_info = Some(info);
                break;
            }
            last_info = Some(info);
        } else {
            break;
        }
        max_devices -= 1;
    }

    if let Some(mut info) = net_info {
        tracing::info!("[net] Found U-Boot Network Device!");
        let net_cfg = get_net_config();
        let mut mac_bytes = net_cfg.mac;
        if mac_bytes == [0, 0, 0, 0, 0, 0] {
            tracing::warn!("[net] Using fallback randomized MAC");
            mac_bytes = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
            let mut seed = crate::clint::mtime();
            for i in 1..6 {
                seed = seed.wrapping_mul(0x6364136229384751).wrapping_add(1);
                mac_bytes[i] = (seed % 256) as u8;
            }
        }

        // Sync configured MAC into U-Boot ethaddr before dev_open (`eth_init`) and program
        // `EMAC0` `MAC_ADDRESS1` directly afterward so `x1_emac`'s hardware unicast MAC filter
        // (`MAC_ADDRESS_CONTROL = 0x0001`) always matches `smoltcp`'s MAC address.
        {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut mac_str = [0u8; 17];
            for i in 0..6 {
                mac_str[i * 3] = HEX[(mac_bytes[i] >> 4) as usize];
                mac_str[i * 3 + 1] = HEX[(mac_bytes[i] & 0x0f) as usize];
                if i < 5 {
                    mac_str[i * 3 + 2] = b':';
                }
            }
            if let Ok(s) = core::str::from_utf8(&mac_str) {
                let _ = uboot::env_set("ethaddr", s);
                let _ = uboot::env_set("eth1addr", s);
            }
        }

        let _ = uboot::dev_close(&mut info);
        let res = uboot::dev_open(&mut info);
        if res != 0 {
            return None;
        }
        uboot::eth_disable_tx_auto_poll();
        uboot::eth_set_mac_addr(&mac_bytes);
        uboot::eth_enable_multicast_rx();

        let mut device = NetDevice::Uboot(UbootNetDevice::new(info));

        let mtime = crate::clint::mtime();
        tracing::info!(
            "[net] MAC: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac_bytes[0],
            mac_bytes[1],
            mac_bytes[2],
            mac_bytes[3],
            mac_bytes[4],
            mac_bytes[5]
        );
        let hardware_addr = HardwareAddress::Ethernet(EthernetAddress(mac_bytes));
        let mut config = Config::new(hardware_addr);

        // Better randomness for ISNs mixed with hardware eFuse key
        let hw_key = crate::storage::wallet_crypto::hardware_wallet_key();
        let mut seed = mtime ^ u64::from_le_bytes([
            hw_key[0], hw_key[1], hw_key[2], hw_key[3],
            hw_key[4], hw_key[5], hw_key[6], hw_key[7],
        ]);
        for _ in 0..16 {
            seed = seed.wrapping_mul(0x6364136229384751).wrapping_add(1);
        }
        config.random_seed = seed;
        config.slaac = true;

        // Initialize ephemeral port counter with randomness
        let start_port = (seed % 16384) as u16 + 49152;
        crate::net::async_tcp::set_starting_port(start_port);

        let start_ts = Instant::from_micros((mtime / (crate::clint::FREQ / 1_000_000)) as i64);
        let mut iface = Interface::new(config, &mut device, start_ts);

        let static_ip = Ipv4Address::new(
            net_cfg.ipv4[0],
            net_cfg.ipv4[1],
            net_cfg.ipv4[2],
            net_cfg.ipv4[3],
        );
        let eui64 = [
            mac_bytes[0] ^ 0x02,
            mac_bytes[1],
            mac_bytes[2],
            0xff,
            0xfe,
            mac_bytes[3],
            mac_bytes[4],
            mac_bytes[5],
        ];
        let link_local_ipv6 = smoltcp::wire::Ipv6Address::from_octets([
            0xfe, 0x80, 0, 0, 0, 0, 0, 0,
            eui64[0], eui64[1], eui64[2], eui64[3],
            eui64[4], eui64[5], eui64[6], eui64[7],
        ]);
        iface.update_ip_addrs(|ip_addrs| {
            ip_addrs.push(IpCidr::new(IpAddress::Ipv4(static_ip), net_cfg.prefix_len)).unwrap();
            ip_addrs.push(IpCidr::new(IpAddress::Ipv6(link_local_ipv6), 64)).unwrap();
        });
        let gw_ip = Ipv4Address::new(
            net_cfg.gateway[0],
            net_cfg.gateway[1],
            net_cfg.gateway[2],
            net_cfg.gateway[3],
        );
        iface.routes_mut().add_default_ipv4_route(gw_ip).unwrap();

        tracing::info!(
            "[net] IP: {}.{}.{}.{}/{}",
            net_cfg.ipv4[0],
            net_cfg.ipv4[1],
            net_cfg.ipv4[2],
            net_cfg.ipv4[3],
            net_cfg.prefix_len
        );

        let mut sockets = SocketSet::new(vec![]);
        let icmp_rx_buffer = IcmpPacketBuffer::new(vec![smoltcp::socket::icmp::PacketMetadata::EMPTY], vec![0; 256]);
        let icmp_tx_buffer = IcmpPacketBuffer::new(vec![smoltcp::socket::icmp::PacketMetadata::EMPTY], vec![0; 256]);
        let icmp_socket = IcmpSocket::new(icmp_rx_buffer, icmp_tx_buffer);
        let icmp_handle = sockets.add(icmp_socket);

        let tcp_rx_buffer = TcpSocketBuffer::new(vec![0; 65535]);
        let tcp_tx_buffer = TcpSocketBuffer::new(vec![0; 65535]);
        let tcp_socket = TcpSocket::new(tcp_rx_buffer, tcp_tx_buffer);
        let tcp_handle = sockets.add(tcp_socket);

        let tcp_rx_buffer_2 = TcpSocketBuffer::new(vec![0; 131072]);
        let tcp_tx_buffer_2 = TcpSocketBuffer::new(vec![0; 65535]);
        let mut tcp_peering = TcpSocket::new(tcp_rx_buffer_2, tcp_tx_buffer_2);
        let _ = tcp_peering.listen(net_cfg.peering_port);
        let peering_handle = sockets.add(tcp_peering);

        let dns_servers = &[smoltcp::wire::Ipv4Address::new(
            net_cfg.dns_server[0],
            net_cfg.dns_server[1],
            net_cfg.dns_server[2],
            net_cfg.dns_server[3],
        ).into()];
        let mut dns_queries = alloc::vec::Vec::new();
        dns_queries.resize_with(8, || None);
        let dns_socket = DnsSocket::new(dns_servers, dns_queries);
        let dns_handle = sockets.add(dns_socket);

        let udp_rx_buffer = smoltcp::socket::udp::PacketBuffer::new(vec![smoltcp::socket::udp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
        let udp_tx_buffer = smoltcp::socket::udp::PacketBuffer::new(vec![smoltcp::socket::udp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
        let udp_socket = smoltcp::socket::udp::Socket::new(udp_rx_buffer, udp_tx_buffer);
        let udp_handle = sockets.add(udp_socket);

        let rpc_handles = core::array::from_fn(|_| {
            let tcp_rx_buffer_3 = TcpSocketBuffer::new(vec![0; 65535]);
            let tcp_tx_buffer_3 = TcpSocketBuffer::new(vec![0; 65535]);
            let mut tcp_rpc = TcpSocket::new(tcp_rx_buffer_3, tcp_tx_buffer_3);
            if net_cfg.rpc_enable {
                let _ = tcp_rpc.listen(net_cfg.rpc_port);
            }
            sockets.add(tcp_rpc)
        });

        let dashboard_handles = core::array::from_fn(|_| {
            let tcp_rx_buffer_4 = TcpSocketBuffer::new(vec![0; 131072]);
            let tcp_tx_buffer_4 = TcpSocketBuffer::new(vec![0; 163840]);
            let mut tcp_dashboard = TcpSocket::new(tcp_rx_buffer_4, tcp_tx_buffer_4);
            if net_cfg.dashboard_enable {
                let _ = tcp_dashboard.listen(net_cfg.dashboard_port);
            }
            sockets.add(tcp_dashboard)
        });

        return Some(NetworkContext {
            iface,
            device,
            sockets,
            tcp_handle,
            icmp_handle,
            dns_handle,
            peering_handle,
            udp_handle,
            rpc_handles,
            dashboard_handles,
            sockets_to_drop: alloc::vec::Vec::new(),
            eui64,
            ipv6_logged: false,
        });
    }

    None
}
