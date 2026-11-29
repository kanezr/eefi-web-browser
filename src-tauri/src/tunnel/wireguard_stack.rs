use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    socket::tcp::{RecvError as TcpRecvError, Socket as TcpSocket, State as TcpState},
    time::Instant,
    wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address},
};

use super::{
    wireguard::{WireGuardPeerEngine, WireGuardUdpTransport},
    wireguard_config::{IpNetwork, WireGuardConfig, WireGuardRoutingTable},
    wireguard_device::WireGuardIpDevice,
};

const DEFAULT_MTU: usize = 1420;
const TCP_BUFFER_SIZE: usize = 64 * 1024;
const MAX_INTERFACE_ADDRESSES: usize = 8;

#[allow(dead_code)]
pub(crate) struct WireGuardIpStack {
    device: WireGuardIpDevice,
    interface: Interface,
    sockets: SocketSet<'static>,
    routes: WireGuardRoutingTable,
}

#[allow(dead_code)]
impl WireGuardIpStack {
    pub(crate) fn new(config: &WireGuardConfig) -> io::Result<Self> {
        let mtu = usize::from(config.interface.mtu.unwrap_or(DEFAULT_MTU as u16));
        if config.interface.addresses.is_empty()
            || config.interface.addresses.len() > MAX_INTERFACE_ADDRESSES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard requires between one and eight interface addresses",
            ));
        }
        if config
            .interface
            .addresses
            .iter()
            .any(|network| !is_unicast_address(network.address))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard interface addresses must be unicast",
            ));
        }
        if mtu < 1280
            && config
                .interface
                .addresses
                .iter()
                .any(|network| network.address.is_ipv6())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard MTU must be at least 1280 when IPv6 is configured",
            ));
        }

        let mut device = WireGuardIpDevice::new(mtu)?;
        let mut interface_config = Config::new(HardwareAddress::Ip);
        let mut random_seed = [0; 8];
        getrandom::fill(&mut random_seed).map_err(|error| {
            io::Error::other(format!("could not seed userspace IP stack: {error}"))
        })?;
        interface_config.random_seed = u64::from_ne_bytes(random_seed);
        let mut interface = Interface::new(interface_config, &mut device, Instant::from_millis(0));

        let mut address_error = false;
        interface.update_ip_addrs(|addresses| {
            for network in &config.interface.addresses {
                if addresses.push(to_ip_cidr(*network)).is_err() {
                    address_error = true;
                    break;
                }
            }
        });
        if address_error {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard interface has more addresses than smoltcp supports",
            ));
        }

        let has_ipv4_route = config
            .peers
            .iter()
            .flat_map(|peer| &peer.allowed_ips)
            .any(|network| network.address.is_ipv4());
        let has_ipv6_route = config
            .peers
            .iter()
            .flat_map(|peer| &peer.allowed_ips)
            .any(|network| network.address.is_ipv6());
        if has_ipv4_route {
            let gateway = config
                .interface
                .addresses
                .iter()
                .find_map(|network| match network.address {
                    IpAddr::V4(address) => Some(Ipv4Address::from(address)),
                    IpAddr::V6(_) => None,
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "IPv4 peer routes require an IPv4 interface address",
                    )
                })?;
            interface.set_any_ip(true);
            interface
                .routes_mut()
                .add_default_ipv4_route(gateway)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "could not add IPv4 tunnel route",
                    )
                })?;
        }
        if has_ipv6_route {
            let gateway = config
                .interface
                .addresses
                .iter()
                .find_map(|network| match network.address {
                    IpAddr::V6(address) => Some(Ipv6Address::from(address)),
                    IpAddr::V4(_) => None,
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "IPv6 peer routes require an IPv6 interface address",
                    )
                })?;
            interface.set_any_ip(true);
            interface
                .routes_mut()
                .add_default_ipv6_route(gateway)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "could not add IPv6 tunnel route",
                    )
                })?;
        }

        Ok(Self {
            device,
            interface,
            sockets: SocketSet::new(Vec::new()),
            routes: WireGuardRoutingTable::new(config),
        })
    }

    pub(crate) fn peer_index_for_address(&self, address: IpAddr) -> Option<usize> {
        self.routes.peer_index_for_address(address)
    }

    pub(crate) fn connect_tcp(
        &mut self,
        remote: SocketAddr,
        local_port: u16,
    ) -> io::Result<SocketHandle> {
        if remote.port() == 0 || local_port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TCP tunnel endpoints require nonzero ports",
            ));
        }
        if self.peer_index_for_address(remote.ip()).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "no WireGuard peer allows the requested destination",
            ));
        }

        let mut socket = TcpSocket::new(
            smoltcp::storage::RingBuffer::new(vec![0; TCP_BUFFER_SIZE]),
            smoltcp::storage::RingBuffer::new(vec![0; TCP_BUFFER_SIZE]),
        );
        socket.set_nagle_enabled(false);
        socket.set_timeout(Some(Duration::from_secs(30).into()));
        socket
            .connect(
                self.interface.context(),
                IpEndpoint::new(to_ip_address(remote.ip()), remote.port()),
                local_port,
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "could not open smoltcp TCP socket",
                )
            })?;
        Ok(self.sockets.add(socket))
    }

    pub(crate) fn tcp_state(&mut self, handle: SocketHandle) -> TcpState {
        self.sockets.get::<TcpSocket>(handle).state()
    }

    pub(crate) fn tcp_read(
        &mut self,
        handle: SocketHandle,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        match self.sockets.get_mut::<TcpSocket>(handle).recv_slice(buffer) {
            Ok(length) => Ok(length),
            Err(TcpRecvError::Finished) => Ok(0),
            Err(TcpRecvError::InvalidState) => Err(io::Error::other(
                "TCP socket is not in a state that permits receiving",
            )),
        }
    }

    pub(crate) fn tcp_write(&mut self, handle: SocketHandle, buffer: &[u8]) -> io::Result<usize> {
        self.sockets
            .get_mut::<TcpSocket>(handle)
            .send_slice(buffer)
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "TCP send buffer is full"))
    }

    pub(crate) fn close_tcp(&mut self, handle: SocketHandle) {
        let _ = self.sockets.remove(handle);
    }

    pub(crate) fn inject(&mut self, packet: Vec<u8>) -> io::Result<()> {
        self.device.inject(packet)
    }

    pub(crate) fn poll(&mut self, timestamp: Instant) -> io::Result<Vec<Vec<u8>>> {
        let _ = self
            .interface
            .poll(timestamp, &mut self.device, &mut self.sockets);
        let transmit_errors = self.device.take_transmit_errors();
        if transmit_errors != 0 {
            return Err(io::Error::other(format!(
                "smoltcp attempted {transmit_errors} invalid or over-capacity transmissions"
            )));
        }
        let mut packets = Vec::new();
        while let Some(packet) = self.device.take_transmitted() {
            packets.push(packet);
        }
        Ok(packets)
    }

    pub(crate) async fn flush_transmit(
        &mut self,
        transport: &mut WireGuardUdpTransport,
        timestamp: Instant,
    ) -> io::Result<()> {
        for packet in self.poll(timestamp)? {
            let (_, destination) =
                WireGuardPeerEngine::packet_addresses(&packet).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "smoltcp generated an invalid IP packet",
                    )
                })?;
            let peer_index = self.peer_index_for_address(destination).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NetworkUnreachable,
                    "smoltcp packet destination has no AllowedIPs route",
                )
            })?;
            if peer_index != transport.peer_index() {
                return Err(io::Error::new(
                    io::ErrorKind::NetworkUnreachable,
                    "smoltcp packet route does not match the active WireGuard peer",
                ));
            }
            transport.send_ip_packet(&packet).await?;
        }
        Ok(())
    }

    pub(crate) async fn receive_and_flush(
        &mut self,
        transport: &mut WireGuardUdpTransport,
        timestamp: Instant,
    ) -> io::Result<()> {
        for packet in transport.receive_ip_packets().await? {
            self.inject(packet)?;
        }
        self.flush_transmit(transport, timestamp).await
    }
}

fn is_unicast_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            !address.is_unspecified() && !address.is_multicast() && !address.is_broadcast()
        }
        IpAddr::V6(address) => !address.is_unspecified() && !address.is_multicast(),
    }
}

fn to_ip_address(address: IpAddr) -> IpAddress {
    match address {
        IpAddr::V4(address) => IpAddress::Ipv4(Ipv4Address::from(address)),
        IpAddr::V6(address) => IpAddress::Ipv6(Ipv6Address::from(address)),
    }
}

fn to_ip_cidr(network: IpNetwork) -> IpCidr {
    IpCidr::new(to_ip_address(network.address), network.prefix)
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::STANDARD, Engine};

    use super::*;
    use crate::tunnel::parse_wireguard_config;

    fn config(addresses: &str, allowed_ips: &str) -> WireGuardConfig {
        let config = format!(
            "[Interface]\nPrivateKey = {}\nAddress = {addresses}\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = {allowed_ips}\n",
            STANDARD.encode([1; 32]),
            STANDARD.encode([2; 32]),
        );
        parse_wireguard_config(&config).expect("parse test config")
    }

    #[test]
    fn stack_routes_allowed_destinations_into_the_wireguard_device() {
        let config = config("10.64.0.2/32", "0.0.0.0/0");
        let mut stack = WireGuardIpStack::new(&config).expect("create IP stack");

        assert_eq!(
            stack.peer_index_for_address("8.8.8.8".parse().unwrap()),
            Some(0)
        );
        let handle = stack
            .connect_tcp("8.8.8.8:443".parse().unwrap(), 40_000)
            .expect("open TCP socket");
        let packets = stack.poll(Instant::from_millis(1)).expect("poll stack");

        assert_eq!(stack.tcp_state(handle), TcpState::SynSent);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][16..20], [8, 8, 8, 8]);
    }

    #[test]
    fn stack_refuses_destinations_without_an_allowed_peer_route() {
        let config = config("10.64.0.2/32", "10.0.0.0/8");
        let mut stack = WireGuardIpStack::new(&config).expect("create IP stack");

        let error = stack
            .connect_tcp("8.8.8.8:443".parse().unwrap(), 40_000)
            .expect_err("destination should be blocked");
        assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
    }

    #[test]
    fn stack_requires_matching_interface_address_families_for_peer_routes() {
        let ipv4_route_without_address = config("fd00::2/128", "0.0.0.0/0");

        let error = match WireGuardIpStack::new(&ipv4_route_without_address) {
            Ok(_) => panic!("stack accepted an IPv4 route without an IPv4 address"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let ipv6_under_mtu = format!(
            "[Interface]\nPrivateKey = {}\nAddress = fd00::2/128\nMTU = 1200\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = ::/0\n",
            STANDARD.encode([1; 32]),
            STANDARD.encode([2; 32]),
        );
        let config = parse_wireguard_config(&ipv6_under_mtu).expect("parse config");
        let error = match WireGuardIpStack::new(&config) {
            Ok(_) => panic!("stack accepted an IPv6 MTU below 1280 bytes"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
