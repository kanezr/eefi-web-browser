use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use boringtun::{
    noise::{Tunn, TunnResult},
    x25519::{PublicKey, StaticSecret},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::{timeout_at, Instant},
};

use super::wireguard_config::{IpNetwork, WireGuardConfig};

const MAX_PACKET_BATCH: usize = 256;
const MAX_PACKET_SIZE: usize = 65_535;
const HANDSHAKE_ATTEMPTS: usize = 3;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(dead_code)]
pub(crate) struct WireGuardPeerEngine {
    tunnel: Tunn,
    allowed_ips: Vec<IpNetwork>,
    interface_addresses: Vec<IpNetwork>,
}

#[allow(dead_code)]
pub(crate) struct WireGuardPacketBatch {
    pub(crate) to_network: Vec<Vec<u8>>,
    pub(crate) to_tunnel: Vec<Vec<u8>>,
}

#[allow(dead_code)]
pub(crate) struct WireGuardUdpTransport {
    socket: UdpSocket,
    endpoint: SocketAddr,
    peer_index: usize,
    engine: WireGuardPeerEngine,
}

#[allow(dead_code)]
impl WireGuardPeerEngine {
    pub(crate) fn new(
        config: &WireGuardConfig,
        peer_index: usize,
        local_index: u32,
    ) -> Result<Self, String> {
        let peer = config
            .peers
            .get(peer_index)
            .ok_or_else(|| "WireGuard peer index is out of range.".to_string())?;
        let allowed_ips = peer.allowed_ips.clone();
        let private_key = StaticSecret::from(*config.interface.private_key.expose());
        let public_key = PublicKey::from(peer.public_key);
        let preshared_key = peer.preshared_key.as_ref().map(|key| *key.expose());
        Ok(Self {
            tunnel: Tunn::new(
                private_key,
                public_key,
                preshared_key,
                peer.persistent_keepalive,
                local_index & 0x00ff_ffff,
                None,
            ),
            allowed_ips,
            interface_addresses: config.interface.addresses.clone(),
        })
    }

    pub(crate) fn start_handshake(&mut self, force_resend: bool) -> Result<Vec<u8>, String> {
        let mut output = [0; 148];
        match self
            .tunnel
            .format_handshake_initiation(&mut output, force_resend)
        {
            TunnResult::WriteToNetwork(packet) => Ok(packet.to_vec()),
            TunnResult::Done => Err("WireGuard did not produce a handshake packet.".to_string()),
            TunnResult::Err(_) => Err("WireGuard rejected handshake generation.".to_string()),
            TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                Err("WireGuard returned an invalid handshake result.".to_string())
            }
        }
    }

    pub(crate) fn encapsulate(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let (source, destination) = Self::packet_addresses(packet)
            .ok_or_else(|| "WireGuard requires a valid IPv4 or IPv6 packet.".to_string())?;
        if !self
            .interface_addresses
            .iter()
            .any(|network| network.address == source)
        {
            return Err("WireGuard packet source is outside the configured interface.".to_string());
        }
        if !self
            .allowed_ips
            .iter()
            .any(|network| network.contains(destination))
        {
            return Err("WireGuard peer does not allow this packet destination.".to_string());
        }
        let mut output = vec![0; packet.len().saturating_add(148).max(148)];
        match self.tunnel.encapsulate(packet, &mut output) {
            TunnResult::WriteToNetwork(packet) => Ok(Some(packet.to_vec())),
            TunnResult::Done => Ok(None),
            TunnResult::Err(_) => Err("WireGuard rejected an IP packet.".to_string()),
            TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                Err("WireGuard returned an invalid encapsulation result.".to_string())
            }
        }
    }

    pub(crate) fn decapsulate(
        &mut self,
        source: IpAddr,
        datagram: &[u8],
    ) -> Result<WireGuardPacketBatch, String> {
        let mut batch = WireGuardPacketBatch {
            to_network: Vec::new(),
            to_tunnel: Vec::new(),
        };
        let mut output = vec![0; MAX_PACKET_SIZE];
        let mut input = datagram;
        for _ in 0..MAX_PACKET_BATCH {
            let result = self.tunnel.decapsulate(Some(source), input, &mut output);
            input = &[];
            match result {
                TunnResult::Done => return Ok(batch),
                TunnResult::Err(_) => {
                    return Err("WireGuard rejected an incoming datagram.".to_string())
                }
                TunnResult::WriteToNetwork(packet) => batch.to_network.push(packet.to_vec()),
                TunnResult::WriteToTunnelV4(packet, _) | TunnResult::WriteToTunnelV6(packet, _) => {
                    let (source, destination) =
                        Self::packet_addresses(packet).ok_or_else(|| {
                            "WireGuard peer returned an invalid IPv4 or IPv6 packet.".to_string()
                        })?;
                    if !self
                        .allowed_ips
                        .iter()
                        .any(|network| network.contains(source))
                    {
                        return Err("WireGuard peer sent a packet outside AllowedIPs.".to_string());
                    }
                    if !self
                        .interface_addresses
                        .iter()
                        .any(|network| network.address == destination)
                    {
                        return Err(
                            "WireGuard peer sent a packet outside the interface addresses."
                                .to_string(),
                        );
                    }
                    batch.to_tunnel.push(packet.to_vec())
                }
            }
        }
        Err("WireGuard packet processing exceeded its batch limit.".to_string())
    }

    pub(crate) fn packet_addresses(packet: &[u8]) -> Option<(IpAddr, IpAddr)> {
        match packet.first()? >> 4 {
            4 => {
                if packet.len() < 20 {
                    return None;
                }
                let header_len = usize::from(packet[0] & 0x0f) * 4;
                let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
                if header_len < 20 || header_len > total_len || total_len > packet.len() {
                    return None;
                }
                Some((
                    IpAddr::V4(Ipv4Addr::new(
                        packet[12], packet[13], packet[14], packet[15],
                    )),
                    IpAddr::V4(Ipv4Addr::new(
                        packet[16], packet[17], packet[18], packet[19],
                    )),
                ))
            }
            6 => {
                if packet.len() < 40 {
                    return None;
                }
                let total_len = 40 + usize::from(u16::from_be_bytes([packet[4], packet[5]]));
                if total_len > packet.len() {
                    return None;
                }
                let source = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[8..24]).ok()?);
                let destination = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).ok()?);
                Some((IpAddr::V6(source), IpAddr::V6(destination)))
            }
            _ => None,
        }
    }

    pub(crate) fn handshake_established(&self) -> bool {
        self.tunnel.time_since_last_handshake().is_some()
    }

    pub(crate) fn update_timers(&mut self) -> Result<Option<Vec<u8>>, String> {
        let mut output = [0; 148];
        match self.tunnel.update_timers(&mut output) {
            TunnResult::WriteToNetwork(packet) => Ok(Some(packet.to_vec())),
            TunnResult::Done => Ok(None),
            TunnResult::Err(_) => Err("WireGuard timer update failed.".to_string()),
            TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                Err("WireGuard returned an invalid timer result.".to_string())
            }
        }
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        let (_, sent, received, _, _) = self.tunnel.stats();
        (sent as u64, received as u64)
    }
}

#[allow(dead_code)]
impl WireGuardUdpTransport {
    pub(crate) async fn connect(
        config: &WireGuardConfig,
        peer_index: usize,
        local_index: u32,
    ) -> io::Result<Self> {
        let endpoint = config
            .peers
            .get(peer_index)
            .and_then(|peer| peer.endpoint.as_ref())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "WireGuard peer has no configured endpoint",
                )
            })?;
        let endpoint = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
            .await?
            .next()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "WireGuard endpoint did not resolve to an address",
                )
            })?;
        Self::connect_to(config, peer_index, local_index, endpoint).await
    }

    async fn connect_to(
        config: &WireGuardConfig,
        peer_index: usize,
        local_index: u32,
        endpoint: SocketAddr,
    ) -> io::Result<Self> {
        if endpoint.port() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard endpoint port must be nonzero",
            ));
        }
        let bind_address = if endpoint.is_ipv4() {
            SocketAddr::from(([0, 0, 0, 0], 0))
        } else {
            SocketAddr::from(([0_u16; 8], 0))
        };
        let socket = UdpSocket::bind(bind_address).await?;
        socket.connect(endpoint).await?;
        let mut transport = Self {
            socket,
            endpoint,
            peer_index,
            engine: WireGuardPeerEngine::new(config, peer_index, local_index)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
        };
        transport.complete_handshake().await?;
        Ok(transport)
    }

    async fn complete_handshake(&mut self) -> io::Result<()> {
        let mut input = vec![0; MAX_PACKET_SIZE];
        for attempt in 0..HANDSHAKE_ATTEMPTS {
            let initiation = self
                .engine
                .start_handshake(attempt > 0)
                .map_err(io::Error::other)?;
            self.send_datagram(&initiation).await?;
            let deadline = Instant::now() + HANDSHAKE_TIMEOUT;

            loop {
                let received = timeout_at(deadline, self.socket.recv(&mut input)).await;
                let length = match received {
                    Ok(result) => result?,
                    Err(_) => break,
                };
                let batch = self
                    .engine
                    .decapsulate(self.endpoint.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for packet in &batch.to_network {
                    self.send_datagram(packet).await?;
                }
                if self.engine.handshake_established() {
                    return Ok(());
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "WireGuard handshake did not complete after three attempts",
        ))
    }

    pub(crate) async fn send_ip_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        if let Some(datagram) = self.engine.encapsulate(packet).map_err(io::Error::other)? {
            self.send_datagram(&datagram).await?;
        }
        Ok(())
    }

    pub(crate) fn peer_index(&self) -> usize {
        self.peer_index
    }

    pub(crate) async fn receive_ip_packets(&mut self) -> io::Result<Vec<Vec<u8>>> {
        let mut input = vec![0; MAX_PACKET_SIZE];
        let length = self.socket.recv(&mut input).await?;
        let batch = self
            .engine
            .decapsulate(self.endpoint.ip(), &input[..length])
            .map_err(io::Error::other)?;
        for packet in &batch.to_network {
            self.send_datagram(packet).await?;
        }
        Ok(batch.to_tunnel)
    }

    pub(crate) async fn update_timers(&mut self) -> io::Result<()> {
        if let Some(packet) = self.engine.update_timers().map_err(io::Error::other)? {
            self.send_datagram(&packet).await?;
        }
        Ok(())
    }

    pub(crate) async fn run(
        mut self,
        mut outgoing: mpsc::Receiver<Vec<u8>>,
        incoming: mpsc::Sender<Vec<u8>>,
        mut shutdown: watch::Receiver<bool>,
    ) -> io::Result<()> {
        enum Event {
            Datagram(io::Result<usize>),
            Outgoing(Option<Vec<u8>>),
            Timer,
            Shutdown,
        }

        let mut input = vec![0; MAX_PACKET_SIZE];
        let mut timer = tokio::time::interval(Duration::from_millis(250));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            let event = tokio::select! {
                result = self.socket.recv(&mut input) => Event::Datagram(result),
                packet = outgoing.recv() => Event::Outgoing(packet),
                _ = timer.tick() => Event::Timer,
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        Event::Shutdown
                    } else {
                        continue;
                    }
                },
            };

            match event {
                Event::Datagram(result) => {
                    let length = result?;
                    let batch = self
                        .engine
                        .decapsulate(self.endpoint.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    for packet in batch.to_network {
                        self.send_datagram(&packet).await?;
                    }
                    for packet in batch.to_tunnel {
                        incoming.send(packet).await.map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "WireGuard IP packet receiver has stopped",
                            )
                        })?;
                    }
                }
                Event::Outgoing(Some(packet)) => self.send_ip_packet(&packet).await?,
                Event::Outgoing(None) | Event::Shutdown => return Ok(()),
                Event::Timer => self.update_timers().await?,
            }
        }
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        self.engine.stats()
    }

    async fn send_datagram(&self, packet: &[u8]) -> io::Result<()> {
        let sent = self.socket.send(packet).await?;
        if sent != packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "WireGuard UDP datagram was not sent in full",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use base64::{engine::general_purpose::STANDARD, Engine};
    use tokio::time::timeout;

    use super::*;
    use crate::tunnel::{parse_wireguard_config, wireguard_stack::WireGuardIpStack};

    fn config(
        private: &[u8; 32],
        peer_public: &[u8; 32],
        interface_address: &str,
        allowed_ips: &str,
    ) -> WireGuardConfig {
        let config = format!(
            "[Interface]\nPrivateKey = {}\nAddress = {interface_address}\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = {allowed_ips}\n",
            STANDARD.encode(private),
            STANDARD.encode(peer_public),
        );
        parse_wireguard_config(&config).expect("parse test config")
    }

    fn public_key(private: [u8; 32]) -> [u8; 32] {
        *PublicKey::from(&StaticSecret::from(private)).as_bytes()
    }

    fn checksum(bytes: &[u8]) -> u16 {
        let mut sum = bytes.chunks_exact(2).fold(0_u32, |sum, word| {
            sum + u32::from(u16::from_be_bytes([word[0], word[1]]))
        });
        if let Some(byte) = bytes.chunks_exact(2).remainder().first() {
            sum += u32::from(*byte) << 8;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn tcp_ipv4_packet(
        source: [u8; 4],
        destination: [u8; 4],
        source_port: u16,
        destination_port: u16,
        sequence: u32,
        acknowledgment: u32,
        flags: u8,
    ) -> Vec<u8> {
        let mut packet = vec![0; 40];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&40_u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = 6;
        packet[12..16].copy_from_slice(&source);
        packet[16..20].copy_from_slice(&destination);
        packet[20..22].copy_from_slice(&source_port.to_be_bytes());
        packet[22..24].copy_from_slice(&destination_port.to_be_bytes());
        packet[24..28].copy_from_slice(&sequence.to_be_bytes());
        packet[28..32].copy_from_slice(&acknowledgment.to_be_bytes());
        packet[32] = 0x50;
        packet[33] = flags;
        packet[34..36].copy_from_slice(&64240_u16.to_be_bytes());

        let mut pseudo_header = Vec::with_capacity(32);
        pseudo_header.extend_from_slice(&source);
        pseudo_header.extend_from_slice(&destination);
        pseudo_header.extend_from_slice(&[0, 6]);
        pseudo_header.extend_from_slice(&20_u16.to_be_bytes());
        pseudo_header.extend_from_slice(&packet[20..]);
        packet[36..38].copy_from_slice(&checksum(&pseudo_header).to_be_bytes());

        let header_checksum = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&header_checksum.to_be_bytes());
        packet
    }

    #[test]
    fn peers_complete_a_boringtun_handshake_without_network_access() {
        let first_private = [1; 32];
        let second_private = [2; 32];
        let first_config = config(
            &first_private,
            &public_key(second_private),
            "10.0.0.1/32",
            "0.0.0.0/0",
        );
        let second_config = config(
            &second_private,
            &public_key(first_private),
            "10.0.0.2/32",
            "0.0.0.0/0",
        );
        let mut first = WireGuardPeerEngine::new(&first_config, 0, 1).expect("first peer");
        let mut second = WireGuardPeerEngine::new(&second_config, 0, 2).expect("second peer");
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

        let initiation = first.start_handshake(false).expect("handshake initiation");
        let response = second
            .decapsulate(loopback, &initiation)
            .expect("server handles initiation")
            .to_network
            .into_iter()
            .next()
            .expect("server response");
        first
            .decapsulate(loopback, &response)
            .expect("client handles response");

        assert!(first.handshake_established());
        let packet = [
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
        ];
        let encrypted = first
            .encapsulate(&packet)
            .expect("encapsulate IP packet")
            .expect("encrypted packet");
        let received = second
            .decapsulate(loopback, &encrypted)
            .expect("server decrypts packet");

        assert_eq!(received.to_tunnel, vec![packet.to_vec()]);
    }

    #[test]
    fn invalid_peer_index_is_rejected() {
        let private = [1; 32];
        let config = config(&private, &public_key([2; 32]), "10.0.0.1/32", "0.0.0.0/0");

        let error = match WireGuardPeerEngine::new(&config, 1, 1) {
            Ok(_) => panic!("invalid peer index was accepted"),
            Err(error) => error,
        };
        assert!(error.contains("out of range"));
    }

    #[test]
    fn udp_transport_requires_an_endpoint_from_the_imported_peer_config() {
        let private = [1; 32];
        let config = config(&private, &public_key([2; 32]), "10.0.0.1/32", "0.0.0.0/0");
        let result = tauri::async_runtime::block_on(WireGuardUdpTransport::connect(&config, 0, 1));

        match result {
            Ok(_) => panic!("transport connected without a configured peer endpoint"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidInput),
        }
    }

    #[test]
    fn outbound_packets_must_match_interface_and_peer_allowed_ips() {
        let private = [1; 32];
        let config = format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.1/32\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 192.0.2.0/24\n",
            STANDARD.encode(private),
            STANDARD.encode(public_key([2; 32])),
        );
        let config = parse_wireguard_config(&config).expect("parse test config");
        let mut engine = WireGuardPeerEngine::new(&config, 0, 1).expect("peer engine");
        let packet = [
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
        ];

        assert!(engine
            .encapsulate(&packet)
            .unwrap_err()
            .contains("destination"));

        let spoofed_source = [
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 9, 192, 0, 2, 1,
        ];
        assert!(engine
            .encapsulate(&spoofed_source)
            .unwrap_err()
            .contains("source"));
    }

    #[test]
    fn udp_transport_handshakes_and_carries_an_encrypted_ip_packet() {
        tauri::async_runtime::block_on(async {
            let first_private = [1; 32];
            let second_private = [2; 32];
            let first_config = config(
                &first_private,
                &public_key(second_private),
                "10.0.0.1/32",
                "0.0.0.0/0",
            );
            let second_config = config(
                &second_private,
                &public_key(first_private),
                "10.0.0.2/32",
                "10.0.0.1/32",
            );
            let mut server_engine =
                WireGuardPeerEngine::new(&second_config, 0, 2).expect("server peer");
            let server = UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind local WireGuard peer");
            let endpoint = server.local_addr().expect("server endpoint");
            let server_task = tauri::async_runtime::spawn(async move {
                let mut input = vec![0; MAX_PACKET_SIZE];
                let (length, source) = server.recv_from(&mut input).await?;
                let batch = server_engine
                    .decapsulate(source.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for response in batch.to_network {
                    server.send_to(&response, source).await?;
                }
                for _ in 0..8 {
                    let (length, source) = server.recv_from(&mut input).await?;
                    let batch = server_engine
                        .decapsulate(source.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    if !batch.to_tunnel.is_empty() {
                        return Ok(batch.to_tunnel);
                    }
                    for response in batch.to_network {
                        server.send_to(&response, source).await?;
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no inner IP packet reached the server",
                ))
            });

            let mut client = timeout(
                Duration::from_secs(3),
                WireGuardUdpTransport::connect_to(&first_config, 0, 1, endpoint),
            )
            .await
            .expect("UDP handshake timed out")
            .expect("UDP handshake succeeded");
            let packet = [
                0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
            ];
            client
                .send_ip_packet(&packet)
                .await
                .expect("send encrypted IP packet");
            let received = timeout(Duration::from_secs(3), server_task)
                .await
                .expect("server packet receive timed out")
                .expect("server task completed")
                .expect("server packet decrypted");

            assert_eq!(received, vec![packet.to_vec()]);
        });
    }

    #[test]
    fn udp_transport_pump_sends_and_receives_inner_packets() {
        tauri::async_runtime::block_on(async {
            let client_private = [1; 32];
            let server_private = [2; 32];
            let client_config = config(
                &client_private,
                &public_key(server_private),
                "10.0.0.1/32",
                "10.0.0.2/32",
            );
            let server_config = config(
                &server_private,
                &public_key(client_private),
                "10.0.0.2/32",
                "10.0.0.1/32",
            );
            let server = UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind local WireGuard peer");
            let endpoint = server.local_addr().expect("server endpoint");
            let server_task = tauri::async_runtime::spawn(async move {
                let mut engine =
                    WireGuardPeerEngine::new(&server_config, 0, 2).expect("server peer");
                let mut input = vec![0; MAX_PACKET_SIZE];
                let (length, source) = server.recv_from(&mut input).await?;
                let initiation = engine
                    .decapsulate(source.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for response in initiation.to_network {
                    server.send_to(&response, source).await?;
                }

                let mut inner_packet = None;
                let mut peer_address = None;
                for _ in 0..8 {
                    let (length, source) = server.recv_from(&mut input).await?;
                    let batch = engine
                        .decapsulate(source.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    for response in batch.to_network {
                        server.send_to(&response, source).await?;
                    }
                    if let Some(packet) = batch.to_tunnel.into_iter().next() {
                        inner_packet = Some(packet);
                        peer_address = Some(source);
                        break;
                    }
                }
                assert!(
                    inner_packet.is_some(),
                    "no inner IP packet reached the peer"
                );
                let reply = [
                    0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 2, 10, 0, 0, 1,
                ];
                let response = engine
                    .encapsulate(&reply)
                    .map_err(io::Error::other)?
                    .ok_or_else(|| io::Error::other("WireGuard reply was not encrypted"))?;
                server
                    .send_to(&response, peer_address.expect("peer address was captured"))
                    .await?;
                Ok::<_, io::Error>(())
            });

            let transport = timeout(
                Duration::from_secs(3),
                WireGuardUdpTransport::connect_to(&client_config, 0, 1, endpoint),
            )
            .await
            .expect("UDP handshake timed out")
            .expect("UDP handshake succeeded");
            let (outgoing_tx, outgoing_rx) = mpsc::channel(1);
            let (incoming_tx, mut incoming_rx) = mpsc::channel(1);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let pump = tauri::async_runtime::spawn(async move {
                transport.run(outgoing_rx, incoming_tx, shutdown_rx).await
            });
            let packet = [
                0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
            ];
            outgoing_tx
                .send(packet.to_vec())
                .await
                .expect("queue outbound packet");

            let received = timeout(Duration::from_secs(3), incoming_rx.recv())
                .await
                .expect("reply packet timed out")
                .expect("reply packet received");
            assert_eq!(
                received,
                [0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 2, 10, 0, 0, 1]
            );
            timeout(Duration::from_secs(3), server_task)
                .await
                .expect("server packet exchange timed out")
                .expect("server task completed")
                .expect("server packet exchange succeeded");
            shutdown_tx.send(true).expect("stop packet pump");
            pump.await
                .expect("packet pump completed")
                .expect("packet pump stopped cleanly");
        });
    }

    #[test]
    fn tcp_handshake_round_trips_through_smoltcp_and_wireguard() {
        tauri::async_runtime::block_on(async {
            let client_private = [1; 32];
            let server_private = [2; 32];
            let client_config = config(
                &client_private,
                &public_key(server_private),
                "10.0.0.1/32",
                "10.0.0.2/32",
            );
            let server_config = config(
                &server_private,
                &public_key(client_private),
                "10.0.0.2/32",
                "10.0.0.1/32",
            );
            let server = UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind local WireGuard peer");
            let endpoint = server.local_addr().expect("server endpoint");
            let server_task = tauri::async_runtime::spawn(async move {
                let mut engine =
                    WireGuardPeerEngine::new(&server_config, 0, 2).expect("server peer");
                let mut input = vec![0; MAX_PACKET_SIZE];
                let (length, source) = server.recv_from(&mut input).await?;
                let initiation = engine
                    .decapsulate(source.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for response in initiation.to_network {
                    server.send_to(&response, source).await?;
                }

                let mut syn = None;
                for _ in 0..8 {
                    let (length, source) = server.recv_from(&mut input).await?;
                    let batch = engine
                        .decapsulate(source.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    if let Some(packet) = batch.to_tunnel.into_iter().next() {
                        if packet[33] & 0x02 != 0 {
                            let client_sequence =
                                u32::from_be_bytes(packet[24..28].try_into().unwrap());
                            let acknowledgment = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                443,
                                40_000,
                                100,
                                client_sequence.wrapping_add(1),
                                0x12,
                            );
                            let response = engine
                                .encapsulate(&acknowledgment)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| {
                                    io::Error::other("WireGuard SYN-ACK was not encrypted")
                                })?;
                            server.send_to(&response, source).await?;
                            syn = Some(packet);
                        } else if packet[33] & 0x10 != 0 && syn.is_some() {
                            return Ok::<_, io::Error>((syn.expect("SYN was recorded"), packet));
                        }
                    }
                    for response in batch.to_network {
                        server.send_to(&response, source).await?;
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no TCP packet reached the WireGuard peer",
                ))
            });

            let mut transport = timeout(
                Duration::from_secs(3),
                WireGuardUdpTransport::connect_to(&client_config, 0, 1, endpoint),
            )
            .await
            .expect("UDP handshake timed out")
            .expect("UDP handshake succeeded");
            let mut stack = WireGuardIpStack::new(&client_config).expect("create smoltcp stack");
            let handle = stack
                .connect_tcp("10.0.0.2:443".parse().unwrap(), 40_000)
                .expect("open smoltcp TCP socket");
            stack
                .flush_transmit(&mut transport, smoltcp::time::Instant::from_millis(1))
                .await
                .expect("send smoltcp packet through WireGuard");
            timeout(
                Duration::from_secs(3),
                stack.receive_and_flush(&mut transport, smoltcp::time::Instant::from_millis(2)),
            )
            .await
            .expect("smoltcp SYN-ACK receive timed out")
            .expect("smoltcp accepted SYN-ACK and sent ACK");
            assert_eq!(
                stack.tcp_state(handle),
                smoltcp::socket::tcp::State::Established
            );

            let (syn, acknowledgment) = timeout(Duration::from_secs(3), server_task)
                .await
                .expect("WireGuard peer receive timed out")
                .expect("server task completed")
                .expect("peer decrypted TCP handshake packets");
            assert_eq!(&syn[16..20], &[10, 0, 0, 2]);
            assert_eq!(syn[33] & 0x02, 0x02, "packet must be a TCP SYN");
            assert_ne!(acknowledgment[33] & 0x10, 0, "packet must acknowledge");
        });
    }

    #[test]
    fn incoming_packets_outside_peer_allowed_ips_are_rejected() {
        let first_private = [1; 32];
        let second_private = [2; 32];
        let first_config = config(
            &first_private,
            &public_key(second_private),
            "10.0.0.9/24",
            "0.0.0.0/0",
        );
        let second_config = config(
            &second_private,
            &public_key(first_private),
            "10.0.0.2/32",
            "10.0.0.1/32",
        );
        let mut first = WireGuardPeerEngine::new(&first_config, 0, 1).expect("first peer");
        let mut second = WireGuardPeerEngine::new(&second_config, 0, 2).expect("second peer");
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let initiation = first.start_handshake(false).expect("handshake initiation");
        let response = second
            .decapsulate(loopback, &initiation)
            .expect("server handles initiation")
            .to_network
            .into_iter()
            .next()
            .expect("server response");
        first
            .decapsulate(loopback, &response)
            .expect("client handles response");

        let packet = [
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 9, 10, 0, 0, 2,
        ];
        let encrypted = first
            .encapsulate(&packet)
            .expect("client permits its configured interface source")
            .expect("encrypted packet");

        let error = match second.decapsulate(loopback, &encrypted) {
            Ok(_) => panic!("peer accepted a source outside AllowedIPs"),
            Err(error) => error,
        };
        assert!(error.contains("AllowedIPs"));
    }
}
