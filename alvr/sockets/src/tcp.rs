use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::canonicalize_socket_addr;
use alvr_common::{
    ConResult, ConnectionError, HandleTryAgain, ToCon, anyhow::Result, con_bail,
    parking_lot::{Mutex, MutexGuard},
    warn,
};
use alvr_packets::CONTROL;
use alvr_session::SocketTransport;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{
    collections::HashMap,
    io::{self, ErrorKind, IoSlice, Read, Write},
    mem,
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, TcpStream,
    },
    sync::Arc,
    time::Duration,
};

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE + mem::size_of::<u32>(); // shard size
const MAX_BATCH_SHARDS: usize = 4;
const MAX_BATCH_BYTES: usize = 8 * 1024;
const TCP_READ_BUFFER_SIZE: usize = 64 * 1024;
// Upper bound on the total payload bytes buffered while reassembling one multi-shard packet
// per stream. Derived from the session max packet size (default 1400 B shards): 16 MiB allows
// thousands of shards while keeping a hostile prefix (huge shards_count) from pinning memory.
const TCP_MAX_REASSEMBLY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

/// Marker text used for a clean TCP peer close (a read returning `Ok(0)`) on the actual
/// socket read path. Wrapped in the existing `ConnectionError::Other` variant so the
/// connection loop can tell a graceful shutdown apart from a dead transport (e.g. USB NCM
/// link loss, which surfaces as an IO error). Use `is_tcp_peer_closed` to detect it.
pub(crate) const TCP_PEER_CLOSED_MSG: &str = "alvr-tcp-peer-closed";

/// Returns true only for a graceful TCP peer close surfaced by the multiplexed read path.
/// Transport resets, timeouts and all other errors return false.
pub fn is_tcp_peer_closed(error: &ConnectionError) -> bool {
    let ConnectionError::Other(err) = error else {
        return false;
    };
    err.chain()
        .any(|cause| cause.to_string() == TCP_PEER_CLOSED_MSG)
}

fn bind_dual_stack_v6(port: u16) -> Result<Socket> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        port,
        0,
        0,
    )))?;
    socket.listen(128)?;

    Ok(socket)
}

fn bind_v4(port: u16) -> Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        port,
    )))?;
    socket.listen(128)?;

    Ok(socket)
}

pub fn bind(timeout: Duration, port: u16) -> Result<TcpListener> {
    let socket = match bind_dual_stack_v6(port) {
        Ok(socket) => socket,
        Err(e) => {
            warn!(
                "Failed to bind dual-stack IPv6 TCP listener on port {port}, falling back to IPv4: {e}"
            );
            bind_v4(port)?
        }
    };

    socket.set_read_timeout(Some(timeout))?;

    Ok(socket.into())
}

pub fn accept_from_server(
    listener: &TcpListener,
    server_ip: Option<IpAddr>,
    timeout: Duration,
) -> ConResult<(TcpStream, SocketAddr)> {
    // Uses timeout set during bind()
    let (socket, server_address) = listener.accept().handle_try_again()?;
    let server_address = canonicalize_socket_addr(server_address);

    if let Some(ip) = server_ip {
        let expected_ip = canonicalize_socket_addr(SocketAddr::new(ip, 0)).ip();
        if server_address.ip() != expected_ip {
            con_bail!(
                "Connected to wrong client: Expected: {expected_ip}, Found {}",
                server_address.ip()
            );
        }
    }

    socket.set_read_timeout(Some(timeout)).to_con()?;
    socket.set_nodelay(true).to_con()?;

    Ok((socket, server_address))
}

pub fn connect_to_client(
    timeout: Duration,
    client_addrs: &[SocketAddr],
) -> ConResult<(TcpStream, SocketAddr)> {
    if client_addrs.is_empty() {
        return alvr_common::try_again();
    }

    let split_timeout = timeout / client_addrs.len() as u32;

    let mut last_err = alvr_common::try_again();
    for &addr in client_addrs {
        match TcpStream::connect_timeout(&addr, split_timeout).handle_try_again() {
            Ok(socket) => {
                socket.set_read_timeout(Some(timeout)).to_con()?;
                socket.set_nodelay(true).to_con()?;

                return Ok((socket, canonicalize_socket_addr(addr)));
            }
            Err(e) => last_err = Err(e),
        }
    }

    last_err
}

fn write_batch(mut writer: impl Write, mut slices: &mut [IoSlice<'_>]) -> io::Result<()> {
    while !slices.is_empty() {
        match writer.write_vectored(slices) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut slices, n),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    Ok(())
}

pub struct MultiplexedTcpWriter {
    inner: Mutex<Arc<Socket>>,
    max_packet_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedTcpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut [u8]) -> Result<()> {
        if buffer.len() > self.max_packet_size && self.max_packet_size <= MAX_BATCH_BYTES / 2 {
            let width = MAX_BATCH_SHARDS.min(MAX_BATCH_BYTES / self.max_packet_size);
            let tile = self.max_packet_size - SHARD_PREFIX_SIZE;
            let payload = &buffer[SHARD_PREFIX_SIZE..];
            let shards_count = payload.len().div_ceil(tile);

            for (group, span) in payload.chunks(width * tile).enumerate() {
                let mut prefixes = [[0; SHARD_PREFIX_SIZE]; MAX_BATCH_SHARDS];
                let mut slices = [IoSlice::new(&[]); MAX_BATCH_SHARDS * 2];
                let mut count = 0;
                for (i, (prefix, data)) in prefixes.iter_mut().zip(span.chunks(tile)).enumerate() {
                    ShardPrefix {
                        stream_id,
                        packet_index,
                        shards_count,
                        shard_index: group * width + i,
                    }
                    .write(prefix);
                    prefix[SHARD_COMMON_PREFIX_SIZE..]
                        .copy_from_slice(&(data.len() as u32).to_le_bytes());
                    slices[2 * i] = IoSlice::new(prefix);
                    slices[2 * i + 1] = IoSlice::new(data);
                    count += 2;
                }

                // Finish partial writes under the same lock, then yield to waiting streams.
                let writer = self.inner.lock();
                write_batch(writer.as_ref(), &mut slices[..count])?;
                MutexGuard::unlock_fair(writer);
            }

            return Ok(());
        }

        super::send_sharded(
            buffer,
            SHARD_PREFIX_SIZE,
            self.max_packet_size,
            stream_id,
            packet_index,
            |shard| {
                let shard_size = (shard.len() - SHARD_PREFIX_SIZE) as u32;
                shard[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
                    .copy_from_slice(&shard_size.to_le_bytes());

                self.inner.lock().as_ref().write_all(shard)?;

                Ok(())
            },
        )
    }
}

struct BufferedSocketReader {
    socket: Arc<Socket>,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl BufferedSocketReader {
    fn new(socket: Arc<Socket>) -> Self {
        Self {
            socket,
            buf: vec![0; TCP_READ_BUFFER_SIZE],
            pos: 0,
            filled: 0,
        }
    }

    fn fill_buf(&mut self) -> ConResult {
        if self.pos < self.filled {
            return Ok(());
        }

        self.pos = 0;
        self.filled = 0;

        let count = (&*self.socket).read(&mut self.buf).handle_try_again()?;
        if count == 0 {
            con_bail!("{TCP_PEER_CLOSED_MSG}");
        }
        self.filled = count;
        Ok(())
    }

    fn read_into_slice(&mut self, dst: &mut [u8], cursor: &mut usize) -> ConResult {
        while *cursor < dst.len() {
            self.fill_buf()?;

            let to_copy = (self.filled - self.pos).min(dst.len() - *cursor);
            dst[*cursor..*cursor + to_copy]
                .copy_from_slice(&self.buf[self.pos..self.pos + to_copy]);
            self.pos += to_copy;
            *cursor += to_copy;
        }
        Ok(())
    }

    fn read_into_vec(&mut self, dst: &mut Vec<u8>, remaining: &mut usize) -> ConResult {
        while *remaining > 0 {
            self.fill_buf()?;

            let to_copy = (self.filled - self.pos).min(*remaining);
            dst.extend_from_slice(&self.buf[self.pos..self.pos + to_copy]);
            self.pos += to_copy;
            *remaining -= to_copy;
        }
        Ok(())
    }

    fn discard_exact(&mut self, remaining: &mut usize) -> ConResult {
        while *remaining > 0 {
            self.fill_buf()?;

            let to_skip = (self.filled - self.pos).min(*remaining);
            self.pos += to_skip;
            *remaining -= to_skip;
        }
        Ok(())
    }
}

enum ShardAction {
    PendingSetup,
    WriteToPacket,
    Discard,
}

struct RecvState {
    prefix: ShardPrefix,
    remaining_payload: usize,
    action: ShardAction,
}

struct InProgressPacket {
    packet_index: u32,
    buffer: Vec<u8>, // contains the SHARD_PREFIX_SIZE leading offset bytes + payload
    shards_count: usize,
    received_shards_count: usize,
}

pub struct MultiplexedTcpReader {
    reader: BufferedSocketReader,
    max_packet_size: usize,
    prefix_buf: [u8; SHARD_PREFIX_SIZE],
    prefix_cursor: usize,
    shard_recv_state: Option<RecvState>,
    in_progress_packets: HashMap<u16, InProgressPacket>,
    // Tracks the active discarded packet_index per stream_id so all subsequent shards of a
    // dropped multi-shard packet are cleanly drained instead of triggering con_bail!.
    discarded_packets: HashMap<u16, u32>,
    used_buffers_poll_timeout: Duration,
}

impl MultiplexedSocketReader for MultiplexedTcpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;

        if self.shard_recv_state.is_none() {
            self.reader
                .read_into_slice(&mut self.prefix_buf, &mut self.prefix_cursor)?;
            self.prefix_cursor = 0;

            let prefix = ShardPrefix::read(&self.prefix_buf);
            let shard_payload_size = u32::from_le_bytes(
                self.prefix_buf[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
                    .try_into()
                    .unwrap(),
            ) as usize;

            let Some(max_reassembly_bytes) = max_shard_data_size.checked_mul(prefix.shards_count)
            else {
                con_bail!(
                    "Shard geometry overflow for stream {}: {max_shard_data_size} * {}",
                    prefix.stream_id,
                    prefix.shards_count
                );
            };
            if max_reassembly_bytes > TCP_MAX_REASSEMBLY_BYTES {
                con_bail!(
                    "Reassembly budget exceeded for stream {}: {max_reassembly_bytes} > {TCP_MAX_REASSEMBLY_BYTES}",
                    prefix.stream_id
                );
            }

            if prefix.shards_count == 0
                || prefix.shard_index >= prefix.shards_count
                || shard_payload_size > max_shard_data_size
            {
                con_bail!(
                    "Invalid shard {} of {} with size {shard_payload_size}",
                    prefix.shard_index,
                    prefix.shards_count
                );
            }

            self.shard_recv_state = Some(RecvState {
                prefix,
                remaining_payload: shard_payload_size,
                action: ShardAction::PendingSetup,
            });
        }

        let shard_state = self.shard_recv_state.as_mut().unwrap();
        let stream_id = shard_state.prefix.stream_id;
        let packet_index = shard_state.prefix.packet_index;
        let shards_count = shard_state.prefix.shards_count;
        let shard_index = shard_state.prefix.shard_index;

        if matches!(shard_state.action, ShardAction::PendingSetup) {
            if let Some(queues) = stream_queues.get(&stream_id) {
                if self.discarded_packets.get(&stream_id) == Some(&packet_index) {
                    shard_state.action = ShardAction::Discard;
                } else if let Some(packet) = self
                    .in_progress_packets
                    .get(&stream_id)
                    .filter(|packet| packet.packet_index == packet_index)
                {
                    if packet.received_shards_count != shard_index {
                        con_bail!(
                            "Out of order shard {shard_index} for stream {stream_id}, expected {}",
                            packet.received_shards_count
                        );
                    }
                    shard_state.action = ShardAction::WriteToPacket;
                } else {
                    self.discarded_packets.remove(&stream_id);

                    if shard_index != 0 {
                        con_bail!("Shard {shard_index} of unknown packet for stream {stream_id}");
                    }

                    // Never discard CONTROL stream packets; for other streams, avoid stalling the
                    // shared TCP multiplexer when a consumer's buffer pool is exhausted.
                    let maybe_buffer = if stream_id == CONTROL {
                        Some(
                            queues
                                .used_buffer_receiver
                                .recv_timeout(self.used_buffers_poll_timeout)
                                .handle_try_again()?,
                        )
                    } else {
                        queues.used_buffer_receiver.try_recv().ok().or_else(|| {
                            self.in_progress_packets
                                .remove(&stream_id)
                                .map(|stale| stale.buffer)
                        })
                    };

                    if let Some(mut buffer) = maybe_buffer {
                        // The first shard prefix dictates the upper bound on packet size.
                        buffer.clear();
                        // Product was already bounds-checked (no overflow, ≤ TCP_MAX_REASSEMBLY_BYTES)
                        // when this packet's prefix was parsed.
                        buffer.reserve(SHARD_PREFIX_SIZE + max_shard_data_size * shards_count);
                        buffer.resize(SHARD_PREFIX_SIZE, 0);

                        if let Some(stale_packet) = self.in_progress_packets.insert(
                            stream_id,
                            InProgressPacket {
                                packet_index,
                                buffer,
                                shards_count,
                                received_shards_count: 0,
                            },
                        ) {
                            queues.used_buffer_sender.send(stale_packet.buffer).ok();
                        }

                        shard_state.action = ShardAction::WriteToPacket;
                    } else {
                        if shards_count > 1 {
                            self.discarded_packets.insert(stream_id, packet_index);
                        }
                        shard_state.action = ShardAction::Discard;
                    }
                }
            } else {
                shard_state.action = ShardAction::Discard;
            }
        }

        match shard_state.action {
            ShardAction::PendingSetup => unreachable!(),
            ShardAction::Discard => {
                self.reader
                    .discard_exact(&mut shard_state.remaining_payload)?;

                if shard_index + 1 == shards_count
                    && self.discarded_packets.get(&stream_id) == Some(&packet_index)
                {
                    self.discarded_packets.remove(&stream_id);
                }

                self.shard_recv_state = None;
                return Ok(());
            }
            ShardAction::WriteToPacket => {
                let Some(packet) = self.in_progress_packets.get_mut(&stream_id) else {
                    con_bail!("Missing in-progress packet for stream {stream_id}");
                };
                self.reader
                    .read_into_vec(&mut packet.buffer, &mut shard_state.remaining_payload)?;

                self.shard_recv_state = None;
                packet.received_shards_count += 1;

                if packet.received_shards_count == packet.shards_count
                    && let Some(packet) = self.in_progress_packets.remove(&stream_id)
                    && let Some(queues) = stream_queues.get(&stream_id)
                {
                    queues
                        .packet_queue
                        .send(ReconstructedPacket {
                            index: packet_index,
                            buffer: packet.buffer,
                        })
                        .ok();
                }
            }
        }

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: TcpStream,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedTcpWriter, MultiplexedTcpReader)> {
    let socket = Arc::new(Socket::from(socket));
    crate::configure_socket(&socket, config, SocketTransport::Tcp)?;

    let writer = MultiplexedTcpWriter {
        inner: Mutex::new(Arc::clone(&socket)),
        max_packet_size: config.max_packet_size,
    };

    let reader = MultiplexedTcpReader {
        reader: BufferedSocketReader::new(socket),
        max_packet_size: config.max_packet_size,
        prefix_buf: [0; SHARD_PREFIX_SIZE],
        prefix_cursor: 0,
        shard_recv_state: None,
        in_progress_packets: HashMap::new(),
        discarded_packets: HashMap::new(),
        used_buffers_poll_timeout: config.timeout,
    };

    Ok((writer, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SocketConnectionConfig, StreamReceiver};
    use alvr_common::ConnectionError;
    use alvr_packets::VIDEO;
    use alvr_session::{SocketBufferConfig, SocketBufferSize};
    use std::{sync::mpsc, thread};

    fn make_loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();
        (client, server)
    }

    fn test_config(max_packet_size: usize, timeout: Duration) -> SocketConnectionConfig {
        SocketConnectionConfig {
            timeout,
            buffer_config: SocketBufferConfig {
                send_size_bytes: SocketBufferSize::Default,
                recv_size_bytes: SocketBufferSize::Default,
            },
            max_packet_size,
            dscp: None,
        }
    }

    fn encode_shard(
        stream_id: u16,
        packet_index: u32,
        shards_count: usize,
        shard_index: usize,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0u8; SHARD_PREFIX_SIZE + payload.len()];
        ShardPrefix {
            stream_id,
            packet_index,
            shards_count,
            shard_index,
        }
        .write(&mut out);
        out[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
            .copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out[SHARD_PREFIX_SIZE..].copy_from_slice(payload);
        out
    }

    fn make_queue(
        max_buffers: usize,
    ) -> (
        StreamRecvQueues,
        mpsc::Receiver<ReconstructedPacket>,
        mpsc::Sender<Vec<u8>>,
    ) {
        let (packet_tx, packet_rx) = mpsc::channel();
        let (used_tx, used_rx) = mpsc::channel();
        for _ in 0..max_buffers {
            used_tx.send(vec![]).unwrap();
        }
        let queues = StreamRecvQueues {
            used_buffer_sender: used_tx.clone(),
            used_buffer_receiver: used_rx,
            packet_queue: packet_tx,
        };
        (queues, packet_rx, used_tx)
    }

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        match res {
            Ok(v) => v,
            Err(e) => panic!("unexpected ConnectionError: {e}"),
        }
    }

    #[test]
    fn partial_batch_resumes_inside_a_slice_and_propagates_errors() {
        struct ShortWriter {
            bytes: Vec<u8>,
            stop: Option<ErrorKind>,
            interrupted: bool,
        }

        impl Write for ShortWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.bytes.len() == 2 && !self.interrupted {
                    self.interrupted = true;
                    return Err(ErrorKind::Interrupted.into());
                }
                if self.bytes.len() == 5
                    && let Some(kind) = self.stop
                {
                    return if kind == ErrorKind::WriteZero {
                        Ok(0)
                    } else {
                        Err(kind.into())
                    };
                }

                let n = data.len().min(2);
                self.bytes.extend_from_slice(&data[..n]);
                Ok(n)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.bytes.flush()
            }
        }

        for stop in [None, Some(ErrorKind::WriteZero), Some(ErrorKind::TimedOut)] {
            let mut writer = ShortWriter {
                bytes: vec![],
                stop,
                interrupted: false,
            };
            let mut slices = [IoSlice::new(b"abc"), IoSlice::new(b"defgh")];
            let result = write_batch(&mut writer, &mut slices);
            if let Some(kind) = stop {
                assert_eq!(result.unwrap_err().kind(), kind);
                assert_eq!(writer.bytes, b"abcde");
            } else {
                result.unwrap();
                assert_eq!(writer.bytes, b"abcdefgh");
            }
        }
    }

    #[test]
    fn tcp_wire_keeps_shard_boundaries_across_batches_and_short_tail() {
        for mtu in [1400, 3000, 4097] {
            let (socket, mut peer) = make_loopback_pair();
            let config = test_config(mtu, Duration::from_secs(1));
            peer.set_read_timeout(Some(config.timeout)).unwrap();
            let (writer, _) = split_multiplexed(socket, &config).unwrap();
            let tile = mtu - SHARD_PREFIX_SIZE;
            let mut buffer = vec![0; SHARD_PREFIX_SIZE];
            buffer.extend((0..tile * 8 + 1).map(|i| (i % 251) as u8));
            let expected: Vec<_> = buffer[SHARD_PREFIX_SIZE..]
                .chunks(tile)
                .enumerate()
                .flat_map(|(i, data)| encode_shard(VIDEO, 9, 9, i, data))
                .collect();

            let send = thread::spawn(move || writer.send(VIDEO, 9, &mut buffer));
            let mut received = vec![0; expected.len()];
            peer.read_exact(&mut received).unwrap();
            send.join().unwrap().unwrap();
            assert_eq!(received, expected);
        }
    }

    #[test]
    fn pooled_video_matches_ordinary_wire_bytes_with_variable_headers() {
        use crate::{PayloadPool, SocketConnection};
        use alvr_common::ViewParams;
        use alvr_packets::VideoPacketHeader;

        let (socket, mut peer) = make_loopback_pair();
        let config = test_config(64, Duration::from_secs(1));
        peer.set_read_timeout(Some(config.timeout)).unwrap();
        let connection = SocketConnection::new(socket, None, &config).unwrap();
        let mut ordinary = connection.request_stream(VIDEO, SocketTransport::Tcp);
        let mut pooled = connection.request_stream(VIDEO, SocketTransport::Tcp);
        let pool = PayloadPool::new(1);
        let mut payload = vec![42; 4096];
        for (is_idr, len, extra) in [(true, 4096, 0), (false, 17, 0), (true, 80, 300)] {
            let header = (
                VideoPacketHeader {
                    timestamp: Duration::from_nanos(len as u64),
                    global_view_params: [ViewParams::DUMMY; 2],
                    foveation_center_shifts: is_idr.then_some([[0.25, -0.125]; 2]),
                    is_idr,
                },
                vec![7u8; extra],
            );
            let data = &mut payload[..len];
            let owned = pool.copy_from_slice(data);
            ordinary.send_header_with_payload(&header, data).unwrap();
            data.fill(99);
            pooled.send_with_payload(&header, owned).unwrap();

            let size = bincode::serde::encode_to_vec(&header, bincode::config::standard())
                .unwrap()
                .len()
                + len;
            let shards = size.div_ceil(config.max_packet_size - SHARD_PREFIX_SIZE);
            let wire_len = size + shards * SHARD_PREFIX_SIZE;
            let mut wire = vec![0; wire_len * 2];
            peer.read_exact(&mut wire).unwrap();
            assert_eq!(&wire[..wire_len], &wire[wire_len..]);
        }
    }

    #[test]
    fn pooled_send_failure_recycles_storage_without_skipping_index() {
        use crate::{PayloadPool, SocketConnection};
        use std::net::UdpSocket;

        let (socket, _peer) = make_loopback_pair();
        let config = test_config(1400, Duration::from_secs(1));
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let connection =
            SocketConnection::new(socket, Some(udp.try_clone().unwrap()), &config).unwrap();
        let mut sender = connection.request_stream(VIDEO, SocketTransport::Udp);
        let pool = PayloadPool::new(1);
        let first = pool.copy_from_slice(b"discard");
        let allocation = first.bytes.as_ptr();
        // An unconnected UDP socket cannot send. Connect it and retry with a new frame.
        assert!(sender.send_with_payload(&(), first).is_err());
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver.set_read_timeout(Some(config.timeout)).unwrap();
        udp.connect(receiver.local_addr().unwrap()).unwrap();
        let next = pool.copy_from_slice(b"idr");
        assert_eq!(next.bytes.as_ptr(), allocation);
        drop(pool);
        sender.send_with_payload(&(), next).unwrap();
        let mut bytes = [0; 64];
        let len = receiver.recv(&mut bytes).unwrap();
        assert_eq!(ShardPrefix::read(&bytes).packet_index, 0);
        assert_eq!(&bytes[SHARD_COMMON_PREFIX_SIZE..len], b"idr");
    }

    #[test]
    fn partial_prefix_timeout_resumes_and_reassembles_multi_shard() {
        let (mut raw_tx, rx_stream) = make_loopback_pair();
        let (_writer, mut reader) =
            split_multiplexed(rx_stream, &test_config(64, Duration::from_millis(50))).unwrap();

        let (video_queues, video_rx, _used_tx) = make_queue(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, video_queues);

        let shard0 = encode_shard(VIDEO, 7, 2, 0, b"hello ");
        let shard1 = encode_shard(VIDEO, 7, 2, 1, b"world!");

        // Send only 5 bytes of the 18-byte prefix: recv() must time out cleanly (no busy-spin).
        raw_tx.write_all(&shard0[..5]).unwrap();
        assert!(matches!(
            reader.recv(&stream_queues),
            Err(ConnectionError::TryAgain(_))
        ));

        // Send the rest of shard0 and shard1.
        raw_tx.write_all(&shard0[5..]).unwrap();
        raw_tx.write_all(&shard1).unwrap();

        unwrap_con(reader.recv(&stream_queues));
        unwrap_con(reader.recv(&stream_queues));

        let reconstructed = video_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(reconstructed.index, 7);
        assert_eq!(&reconstructed.buffer[SHARD_PREFIX_SIZE..], b"hello world!");
    }

    #[test]
    fn full_non_control_stream_discards_multi_shard_packet_without_stalling_control() {
        let (mut raw_tx, rx_stream) = make_loopback_pair();
        let (_writer, mut reader) =
            split_multiplexed(rx_stream, &test_config(64, Duration::from_secs(2))).unwrap();

        let (video_queues, video_rx, video_used_tx) = make_queue(1);
        let (control_queues, control_rx, _control_used_tx) = make_queue(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, video_queues);
        stream_queues.insert(CONTROL, control_queues);

        // Deliver packet 0 on VIDEO to consume the single available buffer (not yet returned).
        raw_tx
            .write_all(&encode_shard(VIDEO, 0, 1, 0, b"pkt0"))
            .unwrap();
        unwrap_con(reader.recv(&stream_queues));
        let pkt0 = video_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt0.index, 0);

        // Interleave a 3-shard VIDEO packet (packet 1, must be discarded without blocking!)
        // with a CONTROL packet (packet 0, must arrive immediately!).
        let sender = thread::spawn(move || {
            raw_tx
                .write_all(&encode_shard(VIDEO, 1, 3, 0, b"drop-0"))
                .unwrap();
            raw_tx
                .write_all(&encode_shard(CONTROL, 0, 1, 0, b"ctrl-ok"))
                .unwrap();
            raw_tx
                .write_all(&encode_shard(VIDEO, 1, 3, 1, b"drop-1"))
                .unwrap();
            raw_tx
                .write_all(&encode_shard(VIDEO, 1, 3, 2, b"drop-2"))
                .unwrap();
            raw_tx
                .write_all(&encode_shard(VIDEO, 2, 2, 0, b"keep-"))
                .unwrap();
            raw_tx
                .write_all(&encode_shard(VIDEO, 2, 2, 1, b"pkt2"))
                .unwrap();
        });

        let start = std::time::Instant::now();
        // Shard 0 of VIDEO pkt 1 (discarded immediately, no 2s stall)
        unwrap_con(reader.recv(&stream_queues));
        // CONTROL pkt 0
        unwrap_con(reader.recv(&stream_queues));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "CONTROL was stalled behind full VIDEO stream"
        );
        let ctrl = control_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(&ctrl.buffer[SHARD_PREFIX_SIZE..], b"ctrl-ok");

        // Shards 1 and 2 of discarded VIDEO pkt 1 must drain cleanly without con_bail!
        unwrap_con(reader.recv(&stream_queues));
        unwrap_con(reader.recv(&stream_queues));
        assert!(video_rx.try_recv().is_err());

        // Return pkt0's buffer, then receive VIDEO pkt 2 and verify StreamReceiver detects loss.
        video_used_tx.send(pkt0.buffer).unwrap();
        unwrap_con(reader.recv(&stream_queues));
        unwrap_con(reader.recv(&stream_queues));
        sender.join().unwrap();

        let mut video_receiver: StreamReceiver<()> = StreamReceiver {
            payload_offset: SHARD_PREFIX_SIZE,
            packet_receiver: video_rx,
            used_buffer_queue: video_used_tx,
            last_packet_index: Some(0),
            _phantom: std::marker::PhantomData,
        };
        let pkt2 = unwrap_con(video_receiver.recv(Duration::from_secs(1)));
        assert!(pkt2.had_packet_loss());
        assert_eq!(&pkt2.buffer[SHARD_PREFIX_SIZE..], b"keep-pkt2");
    }

    #[test]
    fn is_tcp_peer_closed_only_matches_graceful_close() {
        fn eof_marker_err() -> ConResult<()> {
            con_bail!("{TCP_PEER_CLOSED_MSG}")
        }

        let Err(eof) = eof_marker_err() else {
            panic!("expected error")
        };
        assert!(is_tcp_peer_closed(&eof));

        let Err(again) = alvr_common::try_again::<()>() else {
            panic!("expected error")
        };
        assert!(!is_tcp_peer_closed(&again));

        let reset = ConnectionError::Other(alvr_common::anyhow::anyhow!("connection reset"));
        assert!(!is_tcp_peer_closed(&reset));
    }

    #[test]
    fn reassembly_budget_rejects_oversized_shard_geometry() {
        let (mut raw_tx, rx_stream) = make_loopback_pair();
        let (_writer, mut reader) =
            split_multiplexed(rx_stream, &test_config(64, Duration::from_secs(2))).unwrap();

        let (queues, _rx, _used_tx) = make_queue(1);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, queues);

        // A well-formed shard prefix whose advertised shard count would exceed the reassembly
        // budget. It must fail fatally (not TryAgain, not published).
        raw_tx
            .write_all(&encode_shard(VIDEO, 0, 400_000, 0, b"x"))
            .unwrap();

        match reader.recv(&stream_queues) {
            Err(ConnectionError::Other(e)) => {
                let err = ConnectionError::Other(e);
                assert!(!is_tcp_peer_closed(&err));
                assert!(
                    err.to_string().contains("budget"),
                    "expected budget error, got {}",
                    err.to_string()
                );
            }
            Err(ConnectionError::TryAgain(_)) => panic!("budget overflow must be fatal"),
            Ok(()) => panic!("budget overflow must fail"),
        }
    }
}
