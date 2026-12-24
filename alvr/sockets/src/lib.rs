// Note: for SocketConnection, the client uses a server socket, the server uses a client socket.
// This is because the client doesn not have a UI for trusting a server.

// Performance analysis:
// We want to minimize the transmission time for various sizes of packets.
// The current code locks the write socket *per shard* and not *per packet*. This leds to the best
// performance outcome given that the possible packets can be either very small (one shard) or very
// large (hundreds/thousands of shards, for video). if we don't allow interleaving shards, a very
// small packet will need to wait a long time before getting received if there was an ongoing
// transmission of a big packet before. If we allow interleaving shards, small packets can be
// transmitted quicker, with only minimal latency increase for the ongoing transmission of the big
// packet.
// Note: We can't clone the underlying socket for each StreamSender and the mutex around the socket
// cannot be removed. This is because we need to make sure at least shards are written whole.

mod handshake;
mod tcp;
mod udp;

use alvr_common::{
    AnyhowToCon, ConResult, ConnectionError, HandleTryAgain, ToCon, anyhow::Result, con_bail, info,
    parking_lot::Mutex, warn,
};
use alvr_packets::{ClientControlPacket, ServerControlPacket};
use alvr_session::{DscpTos, SocketBufferConfig, SocketBufferSize, SocketTransport};
use bincode::config;
use serde::{Serialize, de::DeserializeOwned};
use socket2::Socket;
use std::{
    cmp::Ordering,
    collections::HashMap,
    marker::PhantomData,
    mem,
    net::{
        IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, TcpStream, UdpSocket,
    },
    ops::{Deref, DerefMut},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

pub use handshake::*;
pub use tcp::is_tcp_peer_closed;

pub const LOCAL_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
pub const SERVER_PORT: u16 = 9943;
pub const CLIENT_PORT: u16 = 9944;
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(2);

pub const MDNS_SERVICE_TYPE: &str = "_alvr._tcp.local.";
pub const MDNS_PROTOCOL_KEY: &str = "protocol";
pub const MDNS_DEVICE_ID_KEY: &str = "device_id";
pub const MDNS_USB_NCM_ADDRS_KEY: &str = "ncm_addrs";
pub const MDNS_USB_NCM_PENDING_KEY: &str = "ncm_pending";

pub const WIRED_CLIENT_HOSTNAME: &str = "client.wired";

pub fn canonicalize_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::V4(SocketAddrV4::new(v4, v6.port()))
            } else {
                SocketAddr::V6(v6)
            }
        }
        SocketAddr::V4(_) => addr,
    }
}

pub fn with_port(addr: SocketAddr, port: u16) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(*v4.ip(), port)),
        SocketAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(
            *v6.ip(),
            port,
            v6.flowinfo(),
            v6.scope_id(),
        )),
    }
}

#[cfg(target_os = "android")]
pub(crate) fn bind_socket_to_android_network(
    fd: std::os::fd::RawFd,
    net_handle: u64,
) -> std::io::Result<()> {
    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: std::ffi::c_int) -> std::ffi::c_int;
    }

    if unsafe { android_setsocknetwork(net_handle, fd) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

const SHARD_COMMON_PREFIX_SIZE: usize = mem::size_of::<u16>() // stream ID
    + mem::size_of::<u32>() // packet index
    + mem::size_of::<u32>() // shards count
    + mem::size_of::<u32>(); // shards index

const UDP_MAX_SEND_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
const UDP_MAX_RECV_BUFFER_SIZE: usize = 4 * 1024 * 1024; // 4 MiB
#[cfg(any(target_os = "linux", target_os = "android"))]
const TCP_NOTSENT_LOWAT_BYTES: u32 = 64 * 1024; // 64 KiB

fn resolve_buffer_size(
    size: SocketBufferSize,
    transport: SocketTransport,
    is_send: bool,
) -> Option<usize> {
    match (transport, size) {
        (_, SocketBufferSize::Default) => None,
        // Keep TCP buffers on OS dynamic autotuning unless explicitly overridden;
        // locking TCP SO_SNDBUF/SO_RCVBUF to huge values causes bufferbloat and disables autotuning.
        (SocketTransport::Tcp, SocketBufferSize::Maximum) => None,
        (SocketTransport::Udp, SocketBufferSize::Maximum) => Some(if is_send {
            UDP_MAX_SEND_BUFFER_SIZE
        } else {
            UDP_MAX_RECV_BUFFER_SIZE
        }),
        // socket2 casts buffer size to c_int; clamp to i32::MAX to prevent negative wrap-around.
        (_, SocketBufferSize::Custom(bytes)) => Some((bytes as usize).min(i32::MAX as usize)),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn set_tcp_notsent_lowat(socket: &Socket, bytes: u32) {
    use std::{
        ffi::{c_int, c_void},
        os::fd::AsRawFd,
    };

    const IPPROTO_TCP: c_int = 6;
    const TCP_NOTSENT_LOWAT: c_int = 25;

    unsafe extern "C" {
        fn setsockopt(
            sockfd: c_int,
            level: c_int,
            optname: c_int,
            optval: *const c_void,
            optlen: u32,
        ) -> c_int;
    }

    let val = bytes;
    // Ignore errors gracefully so older kernels without TCP_NOTSENT_LOWAT keep working.
    unsafe {
        setsockopt(
            socket.as_raw_fd(),
            IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&raw const val).cast(),
            mem::size_of::<u32>() as u32,
        );
    }
}

fn configure_socket(
    socket: &Socket,
    config: &SocketConnectionConfig,
    transport: SocketTransport,
) -> Result<()> {
    info!(
        "Initial socket buffer size: send: {}B, recv: {}B",
        socket.send_buffer_size()?,
        socket.recv_buffer_size()?
    );

    if let Some(size) = resolve_buffer_size(config.buffer_config.send_size_bytes, transport, true) {
        if let Err(e) = socket.set_send_buffer_size(size) {
            info!("Error setting socket send buffer: {e}");
        } else {
            info!(
                "Set socket send buffer succeeded: {}",
                socket.send_buffer_size()?
            );
        }
    }

    if let Some(size) = resolve_buffer_size(config.buffer_config.recv_size_bytes, transport, false)
    {
        if let Err(e) = socket.set_recv_buffer_size(size) {
            info!("Error setting socket recv buffer: {e}");
        } else {
            info!(
                "Set socket recv buffer succeeded: {}",
                socket.recv_buffer_size()?
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    if matches!(transport, SocketTransport::Tcp) {
        set_tcp_notsent_lowat(socket, TCP_NOTSENT_LOWAT_BYTES);
    }

    // https://en.wikipedia.org/wiki/Differentiated_services
    if let Some(dscp) = config.dscp
        && socket
            .local_addr()
            .is_ok_and(|a| a.as_socket_ipv4().is_some())
    {
        let tos = match dscp {
            DscpTos::BestEffort => 0,
            DscpTos::ClassSelector(precedence) => precedence << 3,
            DscpTos::AssuredForwarding {
                class,
                drop_probability,
            } => (class << 3) | drop_probability as u8,
            DscpTos::ExpeditedForwarding => 0b101110,
        };

        socket.set_tos_v4((tos << 2) as u32).ok();
    }

    socket.set_read_timeout(Some(config.timeout))?;

    Ok(())
}

pub fn listen_to_server<T: DeserializeOwned>(
    listener_socket: &TcpListener,
    timeout: Duration,
    client_info: &impl Serialize,
) -> ConResult<(HandshakeConnection, T)> {
    let (mut handshake_connection, _) =
        HandshakeConnection::connect_to(timeout, PeerType::Server(listener_socket))?;

    handshake_connection.send(client_info).to_con()?;

    let config_packet = handshake_connection.recv(timeout)?;

    Ok((handshake_connection, config_packet))
}

pub fn send_restart_signal(
    mut handshake_connection: HandshakeConnection,
    stream_config_packet: impl Serialize,
) -> ConResult<()> {
    // We must send the config packet before, which will be unused
    handshake_connection.send(&stream_config_packet).to_con()?;

    handshake_connection
        .send(&ServerControlPacket::Restarting)
        .to_con()
}

struct ShardPrefix {
    stream_id: u16,
    packet_index: u32,
    shards_count: usize,
    shard_index: usize,
}

impl ShardPrefix {
    fn read(bytes: &[u8]) -> Self {
        Self {
            stream_id: u16::from_le_bytes(bytes[0..2].try_into().unwrap()),
            packet_index: u32::from_le_bytes(bytes[2..6].try_into().unwrap()),
            shards_count: u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize,
            shard_index: u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize,
        }
    }

    fn write(&self, bytes: &mut [u8]) {
        bytes[0..2].copy_from_slice(&self.stream_id.to_le_bytes());
        bytes[2..6].copy_from_slice(&self.packet_index.to_le_bytes());
        bytes[6..10].copy_from_slice(&(self.shards_count as u32).to_le_bytes());
        bytes[10..14].copy_from_slice(&(self.shard_index as u32).to_le_bytes());
    }
}

trait MultiplexedSocketWriter {
    // Note: consts are not trait-safe, we require a method
    fn payload_offset(&self) -> usize;

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut [u8]) -> Result<()>;
}

struct ReconstructedPacket {
    index: u32,
    buffer: Vec<u8>,
}

struct StreamRecvQueues {
    used_buffer_sender: mpsc::Sender<Vec<u8>>,
    used_buffer_receiver: mpsc::Receiver<Vec<u8>>,
    packet_queue: mpsc::Sender<ReconstructedPacket>,
}

trait MultiplexedSocketReader {
    fn payload_offset(&self) -> usize;

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult;
}

/// Memory buffer that contains a hidden prefix
#[derive(Default)]
pub struct Buffer<H = ()> {
    inner: Vec<u8>,
    raw_payload_offset: usize, // this corresponds to prefix + header
    _phantom: PhantomData<H>,
}

impl<H> Deref for Buffer<H> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.inner[self.raw_payload_offset..]
    }
}

impl<H> DerefMut for Buffer<H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner[self.raw_payload_offset..]
    }
}

// Leave space for the transport prefix and variable-size metadata finalized on the send thread.
// Larger headers use the ordinary contiguous send path.
const PAYLOAD_HEADROOM: usize = 256;

#[derive(Clone)]
pub struct PayloadPool(Arc<Mutex<Vec<Vec<u8>>>>);

impl PayloadPool {
    pub fn new(max_spares: usize) -> Self {
        Self(Arc::new(Mutex::new(Vec::with_capacity(max_spares))))
    }

    pub fn copy_from_slice(&self, payload: &[u8]) -> PooledPayload {
        let spare = self.0.lock().pop();
        let mut bytes = spare.unwrap_or_else(|| Vec::with_capacity(PAYLOAD_HEADROOM + payload.len()));
        bytes.resize(PAYLOAD_HEADROOM, 0);
        bytes.extend_from_slice(payload);

        PooledPayload {
            bytes,
            pool: self.clone(),
        }
    }
}

pub struct PooledPayload {
    bytes: Vec<u8>,
    pool: PayloadPool,
}

impl Drop for PooledPayload {
    fn drop(&mut self) {
        let mut buffers = self.pool.0.lock();
        if buffers.len() < buffers.capacity() {
            buffers.push(mem::take(&mut self.bytes));
        }
    }
}

#[derive(Clone)]
pub struct StreamSender<H> {
    inner: Arc<dyn MultiplexedSocketWriter + Send + Sync>,
    stream_id: u16,
    payload_offset: usize,
    next_packet_index: u32,
    used_buffers: Vec<Vec<u8>>,
    _phantom: PhantomData<H>,
}

impl<H> StreamSender<H> {
    /// Shard and send a buffer with zero copies and zero allocations.
    /// The prefix of each shard is written over the previously sent shard to avoid reallocations.
    pub fn send(&mut self, mut buffer: Buffer<H>) -> Result<()> {
        self.send_bytes(&mut buffer.inner)?;
        self.used_buffers.push(buffer.inner);

        Ok(())
    }

    fn send_bytes(&mut self, bytes: &mut [u8]) -> Result<()> {
        self.inner
            .send(self.stream_id, self.next_packet_index, bytes)?;
        self.next_packet_index = self.next_packet_index.wrapping_add(1);

        Ok(())
    }
}

impl<H: Serialize> StreamSender<H> {
    pub fn get_buffer(&mut self, header: &H, raw_payload_len: usize) -> Result<Buffer<H>> {
        let mut buffer = self.used_buffers.pop().unwrap_or_default();

        buffer.resize(self.payload_offset, 0);

        let encoded_payload_size =
            bincode::serde::encode_into_std_write(header, &mut buffer, config::standard())?;

        let raw_payload_offset = self.payload_offset + encoded_payload_size;

        buffer.resize(raw_payload_offset + raw_payload_len, 0);

        Ok(Buffer {
            inner: buffer,
            raw_payload_offset,
            _phantom: PhantomData,
        })
    }

    pub fn send_with_payload(&mut self, header: &H, mut payload: PooledPayload) -> Result<()> {
        let mut buffer = self.get_buffer(header, 0)?;
        let Some(start) = PAYLOAD_HEADROOM.checked_sub(buffer.inner.len()) else {
            buffer
                .inner
                .extend_from_slice(&payload.bytes[PAYLOAD_HEADROOM..]);
            return self.send(buffer);
        };

        payload.bytes[start..PAYLOAD_HEADROOM].copy_from_slice(&buffer.inner);
        self.used_buffers.push(buffer.inner);
        self.send_bytes(&mut payload.bytes[start..])
    }

    pub fn send_header_with_payload(&mut self, header: &H, raw_payload: &[u8]) -> Result<()> {
        let mut buffer = self.get_buffer(header, 0)?;
        buffer.inner.extend_from_slice(raw_payload);
        self.send(buffer)
    }

    pub fn send_header(&mut self, header: &H) -> Result<()> {
        self.send_header_with_payload(header, &[])
    }
}

pub struct ReceiverData<H> {
    buffer: Vec<u8>,
    payload_offset: usize,
    used_buffer_queue: mpsc::Sender<Vec<u8>>,
    had_packet_loss: bool,
    _phantom: PhantomData<H>,
}

impl<H> ReceiverData<H> {
    pub fn had_packet_loss(&self) -> bool {
        self.had_packet_loss
    }
}

impl<H: DeserializeOwned> ReceiverData<H> {
    pub fn get(&self) -> Result<(H, &[u8])> {
        let payload = &self.buffer[self.payload_offset..];

        let (header, decoded_size) =
            bincode::serde::decode_from_slice(payload, config::standard())?;

        Ok((header, &payload[decoded_size..]))
    }

    pub fn get_header(&self) -> Result<H> {
        Ok(self.get()?.0)
    }
}

impl<H> Drop for ReceiverData<H> {
    fn drop(&mut self) {
        self.used_buffer_queue
            .send(mem::take(&mut self.buffer))
            .ok();
    }
}

pub struct StreamReceiver<H> {
    payload_offset: usize,
    packet_receiver: mpsc::Receiver<ReconstructedPacket>,
    used_buffer_queue: mpsc::Sender<Vec<u8>>,
    last_packet_index: Option<u32>,
    _phantom: PhantomData<H>,
}

// `buffer` contains the payload offset by `prefix_size`
fn send_sharded(
    buffer: &mut [u8],
    prefix_size: usize,
    max_packet_size: usize,
    stream_id: u16,
    packet_index: u32,
    mut send_shard: impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let max_shard_size = max_packet_size - prefix_size;
    let payload_size = buffer.len() - prefix_size;
    // rounding up:
    let shards_count = usize::max(payload_size.div_ceil(max_shard_size), 1);

    for shard_idx in 0..shards_count {
        // this overlaps with the previous shard, this is intended behavior and allows to
        // reduce allocations
        let shard_start_position = shard_idx * max_shard_size;
        let shard_size = usize::min(max_shard_size, payload_size - shard_start_position);

        let shard_view = &mut buffer[shard_start_position..][..prefix_size + shard_size];

        ShardPrefix {
            stream_id,
            packet_index,
            shards_count,
            shard_index: shard_idx,
        }
        .write(shard_view);

        send_shard(shard_view)?;
    }

    Ok(())
}

// Wrapping comparison for packet indices.
// Problem: packet indices have a finite bit-width and we have to wrap around upon reaching the
// maximum value. This function provides proper ordering capability when wrapping around. The
// maximum index distance that two packets can have is u32::MAX / 2 (which is plenty for any
// reasonable circumstance).
fn wrapping_cmp(lhs: u32, rhs: u32) -> Ordering {
    const LOWER_BOUND: u32 = u32::MAX / 4;
    const UPPER_BOUND: u32 = u32::MAX - LOWER_BOUND;

    if lhs < LOWER_BOUND && rhs > UPPER_BOUND {
        // lhs wrapped around, so its "unwrapped" value would be `lhs as u64 + u32::MAX`
        Ordering::Greater
    } else if lhs > UPPER_BOUND && rhs < LOWER_BOUND {
        // rhs wrapped around
        Ordering::Less
    } else {
        lhs.cmp(&rhs)
    }
}

impl<H: DeserializeOwned + Serialize> StreamReceiver<H> {
    pub fn recv(&mut self, timeout: Duration) -> ConResult<ReceiverData<H>> {
        let packet = self
            .packet_receiver
            .recv_timeout(timeout)
            .handle_try_again()?;

        let mut had_packet_loss = false;

        if let Some(last_idx) = self.last_packet_index {
            // Use wrapping arithmetics
            match wrapping_cmp(packet.index, last_idx.wrapping_add(1)) {
                Ordering::Equal => (),
                Ordering::Greater => {
                    // Skipped some indices
                    had_packet_loss = true
                }
                Ordering::Less => {
                    // Old packet, discard
                    self.used_buffer_queue.send(packet.buffer).to_con()?;
                    return alvr_common::try_again();
                }
            }
        }
        self.last_packet_index = Some(packet.index);

        Ok(ReceiverData {
            buffer: packet.buffer,
            payload_offset: self.payload_offset,
            used_buffer_queue: self.used_buffer_queue.clone(),
            had_packet_loss,
            _phantom: PhantomData,
        })
    }

    pub fn recv_header(&mut self, timeout: Duration) -> ConResult<H> {
        self.recv(timeout)?.get_header().to_con()
    }
}

pub struct SocketPoller {
    receive_socket: Box<dyn MultiplexedSocketReader + Send>,
    queues: HashMap<u16, StreamRecvQueues>,
}

impl SocketPoller {
    pub fn poll(&mut self) -> ConResult {
        self.receive_socket.recv(&self.queues)
    }
}

pub struct SocketConnectionConfig {
    pub timeout: Duration,
    pub buffer_config: SocketBufferConfig,
    pub max_packet_size: usize,
    pub dscp: Option<DscpTos>,
}

pub enum ServerConnectionResult {
    Connected(SocketConnection),
    Restarting,
}

pub struct SocketConnection {
    tcp_writer: Arc<tcp::MultiplexedTcpWriter>,
    tcp_poller: SocketPoller,
    maybe_udp_writer: Option<Arc<udp::MultiplexedUdpWriter>>,
    maybe_udp_poller: Option<SocketPoller>,
}

impl SocketConnection {
    fn new(
        tcp_stream: TcpStream,
        maybe_udp_socket: Option<UdpSocket>,
        config: &SocketConnectionConfig,
    ) -> ConResult<Self> {
        if config.max_packet_size <= tcp::SHARD_PREFIX_SIZE {
            con_bail!("Packet size must exceed the transport header size");
        }
        let (tcp_writer, tcp_reader) = tcp::split_multiplexed(tcp_stream, config).to_con()?;

        let (maybe_udp_writer, maybe_udp_poller) = match maybe_udp_socket {
            Some(socket) => {
                let (udp_writer, udp_reader) = udp::split_multiplexed(socket, config).to_con()?;

                (
                    Some(Arc::new(udp_writer)),
                    Some(SocketPoller {
                        receive_socket: Box::new(udp_reader),
                        queues: HashMap::new(),
                    }),
                )
            }
            None => (None, None),
        };

        Ok(Self {
            tcp_writer: Arc::new(tcp_writer),
            tcp_poller: SocketPoller {
                receive_socket: Box::new(tcp_reader),
                queues: HashMap::new(),
            },
            maybe_udp_writer,
            maybe_udp_poller,
        })
    }

    // Note: the timeout resets after each internal operation
    pub fn from_client_connection(
        mut handshake_connection: HandshakeConnection,
        stream_config_packet: impl Serialize,
        config: SocketConnectionConfig,
    ) -> ConResult<Self> {
        let client_addr =
            canonicalize_socket_addr(handshake_connection.inner.peer_addr().to_con()?);

        handshake_connection.send(&stream_config_packet).to_con()?;

        handshake_connection
            .send(&ServerControlPacket::StartStream)
            .to_con()?;

        let signal = handshake_connection.recv(config.timeout)?;
        if !matches!(signal, ClientControlPacket::StreamReady) {
            con_bail!("Got unexpected packet waiting for stream ack");
        }

        // is_loopback() check is to skip UDP for wired mode
        let maybe_udp_socket = if client_addr.ip().is_loopback() {
            None
        } else {
            match udp::bind(SERVER_PORT, with_port(client_addr, CLIENT_PORT), None) {
                Ok(socket) => {
                    if udp::probe_peer(&socket, config.timeout).to_con()? {
                        Some(socket)
                    } else {
                        warn!("UDP handshake timed out, falling back to TCP");

                        None
                    }
                }
                Err(e) => {
                    warn!("Failed to create UDP socket, falling back to TCP: {e}");

                    None
                }
            }
        };

        let udp_available = maybe_udp_socket.is_some();
        handshake_connection.send(&udp_available).to_con()?;

        Self::new(handshake_connection.inner, maybe_udp_socket, &config)
    }

    // Note: the timeout resets after each internal operation
    pub fn from_server_connection(
        mut handshake_connection: HandshakeConnection,
        config: SocketConnectionConfig,
        android_net_handle: Option<u64>,
    ) -> ConResult<ServerConnectionResult> {
        let server_addr =
            canonicalize_socket_addr(handshake_connection.inner.peer_addr().to_con()?);

        #[cfg(target_os = "android")]
        if let Some(net_handle) = android_net_handle {
            use std::os::fd::AsRawFd;

            if let Err(e) =
                bind_socket_to_android_network(handshake_connection.inner.as_raw_fd(), net_handle)
            {
                warn!("Failed to bind accepted TCP socket to Android network {net_handle}: {e}");
            }
        }

        match handshake_connection.recv(config.timeout)? {
            ServerControlPacket::StartStream => (),
            ServerControlPacket::Restarting => return Ok(ServerConnectionResult::Restarting),
            _ => con_bail!("Got unexpected packet waiting for stream start"),
        }

        let maybe_udp_socket = if server_addr.ip().is_loopback() {
            None
        } else {
            udp::bind(
                CLIENT_PORT,
                with_port(server_addr, SERVER_PORT),
                android_net_handle,
            )
            .inspect_err(|e| warn!("Failed to create UDP socket, falling back to TCP: {e}"))
            .ok()
        };

        handshake_connection
            .send(&ClientControlPacket::StreamReady)
            .to_con()?;

        if let Some(socket) = &maybe_udp_socket {
            udp::answer_probes(socket, config.timeout).to_con()?;
        }

        let deadline = Instant::now() + config.timeout * 2;
        let udp_available = loop {
            match handshake_connection.recv::<bool>(config.timeout) {
                Err(ConnectionError::TryAgain(_)) if Instant::now() < deadline => continue,
                res => break res?,
            }
        };

        let maybe_udp_socket = if udp_available {
            if maybe_udp_socket.is_none() {
                con_bail!("Server selected UDP but the client UDP socket is unavailable");
            }

            maybe_udp_socket
        } else {
            if maybe_udp_socket.is_some() {
                warn!("UDP handshake failed, falling back to TCP");
            }

            None
        };

        let connection = Self::new(handshake_connection.inner, maybe_udp_socket, &config)?;

        Ok(ServerConnectionResult::Connected(connection))
    }

    pub fn request_stream<T>(
        &self,
        stream_id: u16,
        preferred_transport: SocketTransport,
    ) -> StreamSender<T> {
        let writer: Arc<dyn MultiplexedSocketWriter + Send + Sync> =
            match (preferred_transport, &self.maybe_udp_writer) {
                (SocketTransport::Udp, Some(udp_writer)) => udp_writer.clone(),
                _ => self.tcp_writer.clone(),
            };

        StreamSender {
            payload_offset: writer.payload_offset(),
            inner: writer,
            stream_id,
            next_packet_index: 0,
            used_buffers: vec![],
            _phantom: PhantomData,
        }
    }

    // max_concurrent_buffers: number of buffers allocated by this call which will be reused to
    // receive packets for this stream ID. If packets are not read fast enough, the shards received
    // for this particular stream will be discarded
    pub fn subscribe_to_stream<T>(
        &mut self,
        stream_id: u16,
        preferred_transport: SocketTransport,
        max_concurrent_buffers: usize,
    ) -> StreamReceiver<T> {
        let poller = match (preferred_transport, &mut self.maybe_udp_poller) {
            (SocketTransport::Udp, Some(udp_poller)) => udp_poller,
            _ => &mut self.tcp_poller,
        };

        let (packet_sender, packet_receiver) = mpsc::channel();
        let (used_buffer_sender, used_buffer_receiver) = mpsc::channel();

        for _ in 0..max_concurrent_buffers {
            used_buffer_sender.send(vec![]).ok();
        }

        poller.queues.insert(
            stream_id,
            StreamRecvQueues {
                used_buffer_sender: used_buffer_sender.clone(),
                used_buffer_receiver,
                packet_queue: packet_sender,
            },
        );

        StreamReceiver {
            payload_offset: poller.receive_socket.payload_offset(),
            packet_receiver,
            used_buffer_queue: used_buffer_sender,
            last_packet_index: None,
            _phantom: PhantomData,
        }
    }

    pub fn into_pollers(self) -> (SocketPoller, Option<SocketPoller>) {
        (self.tcp_poller, self.maybe_udp_poller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn canonicalize_socket_addr_handles_v4_mapped_and_scoped_v6() {
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 9944));
        assert_eq!(canonicalize_socket_addr(v4), v4);

        let mapped_loopback = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
            9944,
            0,
            0,
        ));
        let canonical_loopback = canonicalize_socket_addr(mapped_loopback);
        assert_eq!(
            canonical_loopback,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9944))
        );
        assert!(canonical_loopback.ip().is_loopback());

        let scoped_v6 = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            9944,
            7,
            17,
        ));
        let canonical_v6 = canonicalize_socket_addr(scoped_v6);
        assert_eq!(canonical_v6, scoped_v6);
        match canonical_v6 {
            SocketAddr::V6(v6) => {
                assert_eq!(v6.scope_id(), 17);
                assert_eq!(v6.flowinfo(), 7);
            }
            SocketAddr::V4(_) => panic!("expected IPv6 SocketAddr"),
        }
    }

    #[test]
    fn with_port_preserves_scope_id_and_flowinfo() {
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(169, 254, 1, 2), 9944));
        assert_eq!(
            with_port(v4, 9943),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(169, 254, 1, 2), 9943))
        );

        let scoped_v6 = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            9944,
            42,
            17,
        ));
        assert_eq!(
            with_port(scoped_v6, 9943),
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
                9943,
                42,
                17,
            ))
        );
    }

    #[test]
    fn resolve_buffer_size_separates_tcp_and_udp_and_clamps_custom() {
        assert_eq!(
            resolve_buffer_size(SocketBufferSize::Default, SocketTransport::Udp, true),
            None
        );
        assert_eq!(
            resolve_buffer_size(SocketBufferSize::Maximum, SocketTransport::Udp, true),
            Some(UDP_MAX_SEND_BUFFER_SIZE)
        );
        assert_eq!(
            resolve_buffer_size(SocketBufferSize::Maximum, SocketTransport::Udp, false),
            Some(UDP_MAX_RECV_BUFFER_SIZE)
        );
        assert_eq!(
            resolve_buffer_size(SocketBufferSize::Maximum, SocketTransport::Tcp, true),
            None
        );
        assert_eq!(
            resolve_buffer_size(SocketBufferSize::Maximum, SocketTransport::Tcp, false),
            None
        );
        assert_eq!(
            resolve_buffer_size(
                SocketBufferSize::Custom(u32::MAX),
                SocketTransport::Udp,
                false
            ),
            Some(i32::MAX as usize)
        );
        assert_eq!(
            resolve_buffer_size(
                SocketBufferSize::Custom(u32::MAX),
                SocketTransport::Tcp,
                true
            ),
            Some(i32::MAX as usize)
        );
        assert_eq!(
            resolve_buffer_size(
                SocketBufferSize::Custom(262_144),
                SocketTransport::Tcp,
                true
            ),
            Some(262_144)
        );
    }
}
