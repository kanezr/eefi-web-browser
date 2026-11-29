use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::{mpsc, oneshot, watch, Mutex},
    time::timeout,
};

use super::{
    backend::{BackendStatus, BoxedTunnelStream, TunnelBackend, TunnelStats},
    wireguard::{WireGuardPeerEngine, WireGuardUdpTransport},
    wireguard_config::WireGuardConfig,
    wireguard_dns,
    wireguard_stack::WireGuardIpStack,
};

const MAX_ACTIVE_STREAMS: usize = 64;
const MAX_STREAM_CHUNK: usize = 8 * 1024;
const MAX_PENDING_WRITE_BYTES: usize = 2 * 1024 * 1024;
const COMMAND_QUEUE_CAPACITY: usize = 128;
const PACKET_QUEUE_CAPACITY: usize = 256;
const STREAM_DATA_QUEUE_CAPACITY: usize = 8;
const STACK_POLL_INTERVAL: Duration = Duration::from_millis(20);
const DNS_QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_DNS_RESPONSE_SIZE: usize = 4096;

type OpenResult = io::Result<(smoltcp::iface::SocketHandle, mpsc::Receiver<Vec<u8>>)>;

pub(crate) struct WireGuardBackend {
    config: Arc<WireGuardConfig>,
    runtime: Mutex<Option<Runtime>>,
    connected: Arc<AtomicBool>,
    counters: Arc<WireGuardCounters>,
}

struct Runtime {
    commands: mpsc::Sender<Command>,
    task: tauri::async_runtime::JoinHandle<io::Result<()>>,
}

#[derive(Default)]
struct WireGuardCounters {
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
}

struct Connection {
    local_port: u16,
    to_stream: mpsc::Sender<Vec<u8>>,
    pending_write: VecDeque<u8>,
}

enum Command {
    Open {
        remote: SocketAddr,
        response: oneshot::Sender<OpenResult>,
    },
    Write {
        handle: smoltcp::iface::SocketHandle,
        bytes: Vec<u8>,
    },
    Close(smoltcp::iface::SocketHandle),
    TransportFailed(usize),
    Shutdown,
}

enum StackEvent {
    Command(Option<Command>),
    Incoming(Option<Vec<u8>>),
    Tick,
}

impl WireGuardBackend {
    pub(crate) fn new(config: WireGuardConfig) -> Self {
        Self {
            config: Arc::new(config),
            runtime: Mutex::new(None),
            connected: Arc::new(AtomicBool::new(false)),
            counters: Arc::new(WireGuardCounters::default()),
        }
    }

    async fn commands(&self) -> io::Result<mpsc::Sender<Command>> {
        if !self.connected.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "WireGuard backend is not connected",
            ));
        }
        self.runtime
            .lock()
            .await
            .as_ref()
            .map(|runtime| runtime.commands.clone())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "WireGuard backend is not connected",
                )
            })
    }

    async fn dial_ip(&self, address: IpAddr, port: u16) -> io::Result<BoxedTunnelStream> {
        let commands = self.commands().await?;
        let (response_tx, response_rx) = oneshot::channel();
        commands
            .send(Command::Open {
                remote: SocketAddr::new(address, port),
                response: response_tx,
            })
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "WireGuard session stopped before opening the connection",
                )
            })?;
        let (handle, inbound) = response_rx.await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "WireGuard session stopped before opening the connection",
            )
        })??;

        let (browser_stream, stack_stream) = tokio::io::duplex(64 * 1024);
        let stream_commands = commands.clone();
        tauri::async_runtime::spawn(async move {
            relay_stream(stack_stream, stream_commands, handle, inbound).await;
        });
        Ok(Box::new(browser_stream))
    }

    async fn resolve_hostname(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        if self.config.interface.dns.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "WireGuard configuration has no DNS servers; hostname lookup is blocked",
            ));
        }

        let mut last_error = None;
        for resolver in &self.config.interface.dns {
            let mut query_id = [0; 2];
            getrandom::fill(&mut query_id).map_err(|error| {
                io::Error::other(format!("could not seed DNS transaction ID: {error}"))
            })?;
            let query_id = u16::from_be_bytes(query_id);
            match self.query_dns(*resolver, host, query_id).await {
                Ok(addresses) => {
                    let routed: Vec<IpAddr> = addresses
                        .into_iter()
                        .filter(|address| self.config_routes(*address))
                        .collect();
                    if !routed.is_empty() {
                        return Ok(routed);
                    }
                    last_error = Some(io::Error::new(
                        io::ErrorKind::NetworkUnreachable,
                        "DNS returned no addresses allowed by the WireGuard routes",
                    ));
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "WireGuard DNS lookup returned no usable address",
            )
        }))
    }

    fn config_routes(&self, address: IpAddr) -> bool {
        self.config.peers.iter().any(|peer| {
            peer.endpoint.is_some()
                && peer
                    .allowed_ips
                    .iter()
                    .any(|network| network.contains(address))
        })
    }

    async fn query_dns(&self, resolver: IpAddr, host: &str, id: u16) -> io::Result<Vec<IpAddr>> {
        let query = wireguard_dns::build_query(host, id)?;
        timeout(DNS_QUERY_TIMEOUT, async {
            let mut stream = self.dial_ip(resolver, 53).await?;
            let query_length = u16::try_from(query.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "DNS query is too large")
            })?;
            stream.write_all(&query_length.to_be_bytes()).await?;
            stream.write_all(&query).await?;

            let mut length_bytes = [0; 2];
            stream.read_exact(&mut length_bytes).await?;
            let response_length = usize::from(u16::from_be_bytes(length_bytes));
            if !(12..=MAX_DNS_RESPONSE_SIZE).contains(&response_length) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "DNS response length is outside the accepted bounds",
                ));
            }
            let mut response = vec![0; response_length];
            stream.read_exact(&mut response).await?;
            wireguard_dns::parse_response(&response, id)
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "WireGuard DNS query timed out"))?
    }
}

#[async_trait]
impl TunnelBackend for WireGuardBackend {
    async fn connect(&self) -> Result<(), String> {
        let mut runtime = self.runtime.lock().await;
        if self.connected.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(stale) = runtime.take() {
            let _ = stale.task.await;
        }

        let stack = WireGuardIpStack::new(&self.config).map_err(|error| error.to_string())?;
        let mut transports = Vec::new();
        let mut local_index = [0; 4];
        getrandom::fill(&mut local_index)
            .map_err(|error| format!("could not seed WireGuard peer indexes: {error}"))?;
        let base_index = u32::from_ne_bytes(local_index) & 0x00ff_ffff;

        for peer_index in 0..self.config.peers.len() {
            if self.config.peers[peer_index].endpoint.is_none() {
                continue;
            }
            let index = base_index.wrapping_add(peer_index as u32) & 0x00ff_ffff;
            let transport = WireGuardUdpTransport::connect(&self.config, peer_index, index)
                .await
                .map_err(|error| error.to_string())?;
            transports.push(transport);
        }
        if transports.is_empty() {
            return Err("WireGuard configuration has no peer with an endpoint.".to_string());
        }

        let (command_tx, command_rx) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let (incoming_tx, incoming_rx) = mpsc::channel(PACKET_QUEUE_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut peer_senders = HashMap::with_capacity(transports.len());
        let mut transport_tasks = Vec::with_capacity(transports.len());

        for transport in transports {
            let peer_index = transport.peer_index();
            let (outgoing_tx, outgoing_rx) = mpsc::channel(PACKET_QUEUE_CAPACITY);
            peer_senders.insert(peer_index, outgoing_tx);
            let incoming_tx = incoming_tx.clone();
            let shutdown_rx = shutdown_rx.clone();
            let failure_tx = command_tx.clone();
            transport_tasks.push(tauri::async_runtime::spawn(async move {
                if transport
                    .run(outgoing_rx, incoming_tx, shutdown_rx)
                    .await
                    .is_err()
                {
                    let _ = failure_tx.send(Command::TransportFailed(peer_index)).await;
                }
            }));
        }
        drop(incoming_tx);

        self.connected.store(true, Ordering::Release);
        let connected = self.connected.clone();
        let counters = self.counters.clone();
        let task = tauri::async_runtime::spawn(async move {
            let _connected_guard = ConnectedGuard(connected);
            run_actor(
                stack,
                peer_senders,
                command_rx,
                incoming_rx,
                shutdown_tx,
                transport_tasks,
                counters,
            )
            .await
        });
        *runtime = Some(Runtime {
            commands: command_tx,
            task,
        });
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), String> {
        let Some(runtime) = self.runtime.lock().await.take() else {
            self.connected.store(false, Ordering::Release);
            return Ok(());
        };
        let _ = runtime.commands.send(Command::Shutdown).await;
        self.connected.store(false, Ordering::Release);
        runtime
            .task
            .await
            .map_err(|error| format!("WireGuard session task failed: {error}"))?
            .map_err(|error| error.to_string())
    }

    async fn status(&self) -> BackendStatus {
        BackendStatus {
            connected: self.connected.load(Ordering::Acquire),
        }
    }

    async fn stats(&self) -> TunnelStats {
        TunnelStats {
            bytes_sent: self.counters.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.counters.bytes_received.load(Ordering::Relaxed),
        }
    }

    async fn dial(&self, host: &str, port: u16) -> io::Result<BoxedTunnelStream> {
        if port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard destination port must be nonzero",
            ));
        }
        let addresses = match host.parse::<IpAddr>() {
            Ok(address) => vec![address],
            Err(_) => self.resolve_hostname(host).await?,
        };
        let mut last_error = None;
        for address in addresses {
            match self.dial_ip(address, port).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "WireGuard DNS lookup returned no usable address",
            )
        }))
    }
}

struct ConnectedGuard(Arc<AtomicBool>);

impl Drop for ConnectedGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn run_actor(
    mut stack: WireGuardIpStack,
    mut peers: HashMap<usize, mpsc::Sender<Vec<u8>>>,
    mut commands: mpsc::Receiver<Command>,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    shutdown: watch::Sender<bool>,
    transport_tasks: Vec<tauri::async_runtime::JoinHandle<()>>,
    counters: Arc<WireGuardCounters>,
) -> io::Result<()> {
    let result = async {
        let start = Instant::now();
        let mut tick = tokio::time::interval(STACK_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut connections = HashMap::new();
        let mut pending_write_bytes = 0;
        let mut next_local_port = 40_000;

        let result = loop {
            let event = tokio::select! {
                command = commands.recv() => StackEvent::Command(command),
                packet = incoming.recv() => StackEvent::Incoming(packet),
                _ = tick.tick() => StackEvent::Tick,
            };
            match event {
                StackEvent::Command(Some(Command::Open { remote, response })) => {
                    let result = if connections.len() >= MAX_ACTIVE_STREAMS {
                        Err(io::Error::new(
                            io::ErrorKind::ResourceBusy,
                            "WireGuard stream limit reached",
                        ))
                    } else if stack.peer_index_for_address(remote.ip()).is_none() {
                        Err(io::Error::new(
                            io::ErrorKind::NetworkUnreachable,
                            "no WireGuard peer allows the requested destination",
                        ))
                    } else if stack
                        .peer_index_for_address(remote.ip())
                        .is_some_and(|peer_index| !peers.contains_key(&peer_index))
                    {
                        Err(io::Error::new(
                            io::ErrorKind::NetworkUnreachable,
                            "AllowedIPs route has no connected WireGuard peer",
                        ))
                    } else {
                        let local_port = allocate_local_port(&mut next_local_port, &connections)
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::AddrNotAvailable,
                                    "no free local TCP ports remain",
                                )
                            });
                        match local_port {
                            Ok(local_port) => match stack.connect_tcp(remote, local_port) {
                                Ok(handle) => {
                                    let (to_stream, from_stack) =
                                        mpsc::channel(STREAM_DATA_QUEUE_CAPACITY);
                                    connections.insert(
                                        handle,
                                        Connection {
                                            local_port,
                                            to_stream,
                                            pending_write: VecDeque::new(),
                                        },
                                    );
                                    Ok((handle, from_stack))
                                }
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    };
                    if let Err(Ok((handle, _))) = response.send(result) {
                        remove_connection(
                            handle,
                            &mut stack,
                            &mut connections,
                            &mut pending_write_bytes,
                        );
                    }
                }
                StackEvent::Command(Some(Command::Write { handle, bytes })) => {
                    if let Some(connection) = connections.get_mut(&handle) {
                        if pending_write_bytes.saturating_add(bytes.len()) > MAX_PENDING_WRITE_BYTES
                        {
                            remove_connection(
                                handle,
                                &mut stack,
                                &mut connections,
                                &mut pending_write_bytes,
                            );
                        } else {
                            pending_write_bytes += bytes.len();
                            connection.pending_write.extend(bytes);
                        }
                    }
                }
                StackEvent::Command(Some(Command::Close(handle))) => {
                    remove_connection(
                        handle,
                        &mut stack,
                        &mut connections,
                        &mut pending_write_bytes,
                    );
                }
                StackEvent::Command(Some(Command::TransportFailed(peer_index))) => {
                    break Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        format!("WireGuard peer {peer_index} transport stopped"),
                    ));
                }
                StackEvent::Command(Some(Command::Shutdown)) | StackEvent::Command(None) => {
                    break Ok(());
                }
                StackEvent::Incoming(Some(packet)) => {
                    counters
                        .bytes_received
                        .fetch_add(packet.len() as u64, Ordering::Relaxed);
                    if let Err(error) = stack.inject(packet) {
                        break Err(error);
                    }
                }
                StackEvent::Incoming(None) => {
                    break Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "WireGuard peer transports stopped",
                    ));
                }
                StackEvent::Tick => {}
            }

            let timestamp = smoltcp::time::Instant::from_millis(
                start.elapsed().as_millis().min(i64::MAX as u128) as i64,
            );
            service_tcp_writes(&mut stack, &mut connections, &mut pending_write_bytes)?;

            for _ in 0..2 {
                let packets = stack.poll(timestamp)?;
                for packet in packets {
                    let (_, destination) = WireGuardPeerEngine::packet_addresses(&packet)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "smoltcp generated an invalid IP packet",
                            )
                        })?;
                    let peer_index =
                        stack.peer_index_for_address(destination).ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::NetworkUnreachable,
                                "smoltcp packet destination has no AllowedIPs route",
                            )
                        })?;
                    let sender = peers.get_mut(&peer_index).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NetworkUnreachable,
                            "AllowedIPs route has no connected WireGuard peer",
                        )
                    })?;
                    sender.send(packet.clone()).await.map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::NotConnected,
                            "WireGuard peer packet queue has stopped",
                        )
                    })?;
                    counters
                        .bytes_sent
                        .fetch_add(packet.len() as u64, Ordering::Relaxed);
                }
                service_tcp_reads(&mut stack, &mut connections)?;
            }
        };
        result
    }
    .await;

    let _ = shutdown.send(true);
    peers.clear();
    for task in transport_tasks {
        if task.await.is_err() {
            return Err(io::Error::other("WireGuard peer transport task failed"));
        }
    }
    result
}

fn allocate_local_port(
    next_port: &mut u16,
    connections: &HashMap<smoltcp::iface::SocketHandle, Connection>,
) -> Option<u16> {
    for _ in 0..u16::MAX {
        let candidate = *next_port;
        *next_port = if candidate == u16::MAX {
            40_000
        } else {
            candidate + 1
        };
        if candidate != 0
            && !connections
                .values()
                .any(|connection| connection.local_port == candidate)
        {
            return Some(candidate);
        }
    }
    None
}

fn service_tcp_writes(
    stack: &mut WireGuardIpStack,
    connections: &mut HashMap<smoltcp::iface::SocketHandle, Connection>,
    pending_write_bytes: &mut usize,
) -> io::Result<()> {
    for (handle, connection) in connections.iter_mut() {
        while !connection.pending_write.is_empty() {
            let (first, second) = connection.pending_write.as_slices();
            let data = if first.is_empty() { second } else { first };
            match stack.tcp_write(*handle, data) {
                Ok(0) => break,
                Ok(written) => {
                    for _ in 0..written {
                        connection.pending_write.pop_front();
                    }
                    *pending_write_bytes = pending_write_bytes.saturating_sub(written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn service_tcp_reads(
    stack: &mut WireGuardIpStack,
    connections: &mut HashMap<smoltcp::iface::SocketHandle, Connection>,
) -> io::Result<()> {
    let mut close = Vec::new();
    for (handle, connection) in connections.iter_mut() {
        let state = stack.tcp_state(*handle);
        if !matches!(
            state,
            smoltcp::socket::tcp::State::Established | smoltcp::socket::tcp::State::CloseWait
        ) {
            if state == smoltcp::socket::tcp::State::Closed {
                close.push(*handle);
            }
            continue;
        }
        match connection.to_stream.try_reserve() {
            Ok(permit) => {
                let mut buffer = vec![0; MAX_STREAM_CHUNK];
                match stack.tcp_read(*handle, &mut buffer) {
                    Ok(0) => {
                        drop(permit);
                        if state == smoltcp::socket::tcp::State::CloseWait {
                            close.push(*handle);
                        }
                    }
                    Ok(length) => permit.send(buffer[..length].to_vec()),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => drop(permit),
                    Err(_) => {
                        drop(permit);
                        close.push(*handle);
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => close.push(*handle),
            Err(mpsc::error::TrySendError::Full(_)) => {}
        }
    }
    for handle in close {
        if connections.remove(&handle).is_some() {
            stack.close_tcp(handle);
        }
    }
    Ok(())
}

fn remove_connection(
    handle: smoltcp::iface::SocketHandle,
    stack: &mut WireGuardIpStack,
    connections: &mut HashMap<smoltcp::iface::SocketHandle, Connection>,
    pending_write_bytes: &mut usize,
) {
    if let Some(connection) = connections.remove(&handle) {
        *pending_write_bytes = pending_write_bytes.saturating_sub(connection.pending_write.len());
        stack.close_tcp(handle);
    }
}

async fn relay_stream(
    stream: DuplexStream,
    commands: mpsc::Sender<Command>,
    handle: smoltcp::iface::SocketHandle,
    mut inbound: mpsc::Receiver<Vec<u8>>,
) {
    enum Event {
        BrowserRead(io::Result<usize>),
        TunnelRead(Option<Vec<u8>>),
    }

    let (mut browser_read, mut browser_write) = tokio::io::split(stream);
    let mut buffer = vec![0; MAX_STREAM_CHUNK];
    loop {
        let event = tokio::select! {
            result = browser_read.read(&mut buffer) => Event::BrowserRead(result),
            packet = inbound.recv() => Event::TunnelRead(packet),
        };
        match event {
            Event::BrowserRead(Ok(0)) | Event::BrowserRead(Err(_)) => break,
            Event::BrowserRead(Ok(length)) => {
                if commands
                    .send(Command::Write {
                        handle,
                        bytes: buffer[..length].to_vec(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Event::TunnelRead(Some(packet)) => {
                if browser_write.write_all(&packet).await.is_err() {
                    break;
                }
            }
            Event::TunnelRead(None) => {
                let _ = browser_write.shutdown().await;
                break;
            }
        }
    }
    let _ = commands.send(Command::Close(handle)).await;
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use tokio::{io::AsyncWriteExt, net::UdpSocket, time::timeout};

    use super::*;
    use crate::tunnel::{parse_wireguard_config, wireguard::WireGuardPeerEngine};

    fn public_key(private: [u8; 32]) -> [u8; 32] {
        *boringtun::x25519::PublicKey::from(&boringtun::x25519::StaticSecret::from(private))
            .as_bytes()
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
        payload: &[u8],
    ) -> Vec<u8> {
        let mut packet = vec![0; 40 + payload.len()];
        packet[0] = 0x45;
        let total_length = packet.len() as u16;
        packet[2..4].copy_from_slice(&total_length.to_be_bytes());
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
        packet[40..].copy_from_slice(payload);

        let tcp_length = (packet.len() - 20) as u16;
        let mut pseudo_header = Vec::with_capacity(12 + usize::from(tcp_length));
        pseudo_header.extend_from_slice(&source);
        pseudo_header.extend_from_slice(&destination);
        pseudo_header.extend_from_slice(&[0, 6]);
        pseudo_header.extend_from_slice(&tcp_length.to_be_bytes());
        pseudo_header.extend_from_slice(&packet[20..]);
        packet[36..38].copy_from_slice(&checksum(&pseudo_header).to_be_bytes());

        let header_checksum = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&header_checksum.to_be_bytes());
        packet
    }

    fn dns_ipv4_answer(query: &[u8], address: [u8; 4]) -> Vec<u8> {
        let mut response = query.to_vec();
        response[2..4].copy_from_slice(&0x8180_u16.to_be_bytes());
        response[6..8].copy_from_slice(&1_u16.to_be_bytes());
        response[8..10].fill(0);
        response[10..12].fill(0);
        response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
        response.extend_from_slice(&address);
        response
    }

    #[test]
    fn backend_dials_through_smoltcp_and_wireguard() {
        tauri::async_runtime::block_on(async {
            let client_private = [1; 32];
            let server_private = [2; 32];
            let server = UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind local WireGuard peer");
            let endpoint = server.local_addr().expect("server endpoint");
            let server_config = parse_wireguard_config(&format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.2/32\n\
                 [Peer]\nPublicKey = {}\nAllowedIPs = 10.0.0.1/32\n",
                STANDARD.encode(server_private),
                STANDARD.encode(public_key(client_private)),
            ))
            .expect("parse server config");
            let server_task = tauri::async_runtime::spawn(async move {
                let mut engine =
                    WireGuardPeerEngine::new(&server_config, 0, 2).expect("server peer");
                let mut input = vec![0; 65_535];
                let (length, source) = server.recv_from(&mut input).await?;
                let initiation = engine
                    .decapsulate(source.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for response in initiation.to_network {
                    server.send_to(&response, source).await?;
                }
                let mut observed_packets = Vec::new();
                for _ in 0..8 {
                    let (length, source) =
                        match timeout(Duration::from_secs(1), server.recv_from(&mut input)).await {
                            Ok(result) => result?,
                            Err(_) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    format!("peer packets observed: {observed_packets:?}"),
                                ))
                            }
                        };
                    let batch = engine
                        .decapsulate(source.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    for packet in batch.to_tunnel {
                        let header_length = usize::from(packet[0] & 0x0f) * 4;
                        let tcp_header_length = usize::from(packet[header_length + 12] >> 4) * 4;
                        let payload_start = header_length + tcp_header_length;
                        let flags = packet[header_length + 13];
                        observed_packets.push((
                            flags,
                            packet.get(payload_start..).unwrap_or_default().to_vec(),
                        ));
                        if flags & 0x02 != 0 && flags & 0x10 == 0 {
                            let client_sequence = u32::from_be_bytes(
                                packet[header_length + 4..header_length + 8]
                                    .try_into()
                                    .unwrap(),
                            );
                            let client_port = u16::from_be_bytes(
                                packet[header_length..header_length + 2].try_into().unwrap(),
                            );
                            let syn_ack = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                443,
                                client_port,
                                100,
                                client_sequence.wrapping_add(1),
                                0x12,
                                &[],
                            );
                            let response = engine
                                .encapsulate(&syn_ack)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| {
                                    io::Error::other("WireGuard SYN-ACK was not encrypted")
                                })?;
                            server.send_to(&response, source).await?;
                        } else if packet.get(payload_start..) == Some(b"hello".as_slice()) {
                            let client_sequence = u32::from_be_bytes(
                                packet[header_length + 4..header_length + 8]
                                    .try_into()
                                    .unwrap(),
                            );
                            let client_port = u16::from_be_bytes(
                                packet[header_length..header_length + 2].try_into().unwrap(),
                            );
                            let reply = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                443,
                                client_port,
                                101,
                                client_sequence.wrapping_add(5),
                                0x18,
                                b"world",
                            );
                            let response = engine
                                .encapsulate(&reply)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| {
                                    io::Error::other("WireGuard TCP reply was not encrypted")
                                })?;
                            server.send_to(&response, source).await?;
                            return Ok::<_, io::Error>(());
                        }
                    }
                    for response in batch.to_network {
                        server.send_to(&response, source).await?;
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no smoltcp packet reached the WireGuard peer",
                ))
            });
            let client_config = parse_wireguard_config(&format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.1/32\n\
                 [Peer]\nPublicKey = {}\nEndpoint = {endpoint}\nAllowedIPs = 10.0.0.2/32\n",
                STANDARD.encode(client_private),
                STANDARD.encode(public_key(server_private)),
            ))
            .expect("parse client config");
            let backend = WireGuardBackend::new(client_config);

            timeout(Duration::from_secs(3), backend.connect())
                .await
                .expect("WireGuard connect timed out")
                .expect("WireGuard backend connected");
            assert!(backend.status().await.connected);
            let mut stream = backend
                .dial("10.0.0.2", 443)
                .await
                .expect("open TCP stream through WireGuard");
            timeout(Duration::from_secs(3), stream.write_all(b"hello"))
                .await
                .expect("write to the WireGuard TCP stream timed out")
                .expect("write to the WireGuard TCP stream");
            let server_result = timeout(Duration::from_secs(3), server_task)
                .await
                .expect("peer receive timed out")
                .expect("server task completed");
            if let Err(error) = server_result {
                panic!(
                    "peer did not complete the test stream exchange: {error}; stats: {:?}",
                    backend.stats().await
                );
            }
            let mut response = [0; 5];
            timeout(Duration::from_secs(3), stream.read_exact(&mut response))
                .await
                .expect("read from the WireGuard TCP stream timed out")
                .expect("read from the WireGuard TCP stream");
            assert_eq!(&response, b"world");
            backend
                .disconnect()
                .await
                .expect("disconnect WireGuard backend");
            assert!(!backend.status().await.connected);
        });
    }

    #[test]
    fn backend_rejects_hostnames_instead_of_resolving_outside_the_tunnel() {
        tauri::async_runtime::block_on(async {
            let config = format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.1/32\n\
                 [Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0\n",
                STANDARD.encode([1; 32]),
                STANDARD.encode([2; 32]),
            );
            let backend = WireGuardBackend::new(
                parse_wireguard_config(&config).expect("parse WireGuard test config"),
            );
            let error = match backend.dial("example.test", 443).await {
                Ok(_) => panic!("hostname used an unsupported direct resolver"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
            assert!(!backend.status().await.connected);
        });
    }

    #[test]
    fn hostname_dns_query_uses_wireguard_and_rejects_unrouted_answers() {
        tauri::async_runtime::block_on(async {
            let client_private = [3; 32];
            let server_private = [4; 32];
            let server = UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind local WireGuard peer");
            let endpoint = server.local_addr().expect("server endpoint");
            let server_config = parse_wireguard_config(&format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.2/32\n\
                 [Peer]\nPublicKey = {}\nAllowedIPs = 10.0.0.1/32\n",
                STANDARD.encode(server_private),
                STANDARD.encode(public_key(client_private)),
            ))
            .expect("parse server config");
            let server_task = tauri::async_runtime::spawn(async move {
                let mut engine =
                    WireGuardPeerEngine::new(&server_config, 0, 2).expect("server peer");
                let mut input = vec![0; 65_535];
                let (length, source) = server.recv_from(&mut input).await?;
                let initiation = engine
                    .decapsulate(source.ip(), &input[..length])
                    .map_err(io::Error::other)?;
                for response in initiation.to_network {
                    server.send_to(&response, source).await?;
                }

                let mut query_bytes = Vec::new();
                for _ in 0..16 {
                    let (length, source) =
                        timeout(Duration::from_secs(2), server.recv_from(&mut input))
                            .await
                            .map_err(|_| {
                                io::Error::new(io::ErrorKind::TimedOut, "DNS packet timed out")
                            })??;
                    let batch = engine
                        .decapsulate(source.ip(), &input[..length])
                        .map_err(io::Error::other)?;
                    for packet in batch.to_tunnel {
                        let header_length = usize::from(packet[0] & 0x0f) * 4;
                        let tcp_header_length = usize::from(packet[header_length + 12] >> 4) * 4;
                        let payload_start = header_length + tcp_header_length;
                        let flags = packet[header_length + 13];
                        let client_port = u16::from_be_bytes(
                            packet[header_length..header_length + 2].try_into().unwrap(),
                        );
                        let destination_port = u16::from_be_bytes(
                            packet[header_length + 2..header_length + 4]
                                .try_into()
                                .unwrap(),
                        );
                        let client_sequence = u32::from_be_bytes(
                            packet[header_length + 4..header_length + 8]
                                .try_into()
                                .unwrap(),
                        );
                        if flags & 0x02 != 0 && flags & 0x10 == 0 {
                            let syn_ack = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                destination_port,
                                client_port,
                                100,
                                client_sequence.wrapping_add(1),
                                0x12,
                                &[],
                            );
                            let response = engine
                                .encapsulate(&syn_ack)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| {
                                    io::Error::other("WireGuard SYN-ACK not encrypted")
                                })?;
                            server.send_to(&response, source).await?;
                            continue;
                        }

                        let payload = packet.get(payload_start..).unwrap_or_default();
                        if payload.is_empty() {
                            continue;
                        }
                        query_bytes.extend_from_slice(payload);
                        if query_bytes.len() < 2 {
                            let acknowledgment = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                destination_port,
                                client_port,
                                101,
                                client_sequence.wrapping_add(payload.len() as u32),
                                0x10,
                                &[],
                            );
                            let response = engine
                                .encapsulate(&acknowledgment)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| io::Error::other("WireGuard ACK not encrypted"))?;
                            server.send_to(&response, source).await?;
                            continue;
                        }
                        let query_length =
                            usize::from(u16::from_be_bytes([query_bytes[0], query_bytes[1]]));
                        if query_bytes.len() < query_length + 2 {
                            let acknowledgment = tcp_ipv4_packet(
                                [10, 0, 0, 2],
                                [10, 0, 0, 1],
                                destination_port,
                                client_port,
                                101,
                                client_sequence.wrapping_add(payload.len() as u32),
                                0x10,
                                &[],
                            );
                            let response = engine
                                .encapsulate(&acknowledgment)
                                .map_err(io::Error::other)?
                                .ok_or_else(|| io::Error::other("WireGuard ACK not encrypted"))?;
                            server.send_to(&response, source).await?;
                            continue;
                        }

                        let query = &query_bytes[2..query_length + 2];
                        let dns_response = dns_ipv4_answer(query, [203, 0, 113, 9]);
                        let mut framed_response =
                            (dns_response.len() as u16).to_be_bytes().to_vec();
                        framed_response.extend_from_slice(&dns_response);
                        let tcp_response = tcp_ipv4_packet(
                            [10, 0, 0, 2],
                            [10, 0, 0, 1],
                            destination_port,
                            client_port,
                            101,
                            client_sequence.wrapping_add(payload.len() as u32),
                            0x18,
                            &framed_response,
                        );
                        let response = engine
                            .encapsulate(&tcp_response)
                            .map_err(io::Error::other)?
                            .ok_or_else(|| {
                                io::Error::other("WireGuard DNS response was not encrypted")
                            })?;
                        server.send_to(&response, source).await?;
                        return Ok::<_, io::Error>(query.to_vec());
                    }
                    for response in batch.to_network {
                        server.send_to(&response, source).await?;
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "WireGuard peer did not receive a complete DNS query",
                ))
            });

            let client_config = parse_wireguard_config(&format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.1/32\nDNS = 10.0.0.2\n\
                 [Peer]\nPublicKey = {}\nEndpoint = {endpoint}\nAllowedIPs = 10.0.0.2/32\n",
                STANDARD.encode(client_private),
                STANDARD.encode(public_key(server_private)),
            ))
            .expect("parse client config");
            let backend = WireGuardBackend::new(client_config);
            timeout(Duration::from_secs(3), backend.connect())
                .await
                .expect("WireGuard connect timed out")
                .expect("WireGuard backend connected");

            let error = match timeout(Duration::from_secs(3), backend.dial("example.test", 443))
                .await
                .expect("hostname lookup timed out")
            {
                Ok(_) => panic!("unrouted DNS answer unexpectedly connected"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
            let observed_query = timeout(Duration::from_secs(3), server_task)
                .await
                .expect("DNS peer response timed out")
                .expect("DNS peer task completed")
                .expect("DNS query reached the WireGuard peer");
            assert_eq!(&observed_query[4..6], &[0, 2]);
            assert!(observed_query
                .windows(b"example\x04test".len())
                .any(|window| window == b"example\x04test"));
            backend
                .disconnect()
                .await
                .expect("disconnect WireGuard backend");
        });
    }

    #[test]
    fn stream_relay_forwards_browser_writes_to_the_tcp_actor() {
        tauri::async_runtime::block_on(async {
            let (commands_tx, mut commands_rx) = mpsc::channel(2);
            let (browser_stream, stack_stream) = tokio::io::duplex(1024);
            let (_inbound_tx, inbound_rx) = mpsc::channel(1);
            let mut socket_set = smoltcp::iface::SocketSet::new(Vec::new());
            let handle = socket_set.add(smoltcp::socket::tcp::Socket::new(
                smoltcp::storage::RingBuffer::new(vec![0; 64]),
                smoltcp::storage::RingBuffer::new(vec![0; 64]),
            ));
            tauri::async_runtime::spawn(async move {
                relay_stream(stack_stream, commands_tx, handle, inbound_rx).await;
            });

            let mut browser_stream = browser_stream;
            browser_stream
                .write_all(b"hello")
                .await
                .expect("write browser-side test data");
            let command = timeout(Duration::from_secs(1), commands_rx.recv())
                .await
                .expect("stream relay timed out")
                .expect("stream relay sent a command");
            match command {
                Command::Write { bytes, .. } => assert_eq!(bytes, b"hello"),
                _ => panic!("stream relay emitted a non-write command"),
            }
        });
    }
}
