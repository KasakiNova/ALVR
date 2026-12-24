use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::canonicalize_socket_addr;
use alvr_common::{ConResult, HandleTryAgain, anyhow::Result};
use alvr_session::SocketTransport;
use socket2::{Domain, MaybeUninitSlice, Protocol, SockAddr, SockRef, Socket, Type};
use std::ffi::c_int;
use std::{
    cmp::Ordering,
    collections::HashMap,
    mem::MaybeUninit,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket},
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

const PROBE_PACKET: &[u8] = b"ALVR_PRB";
const PROBE_ACK_PACKET: &[u8] = b"ALVR_ACK";
const PROBE_SEND_INTERVAL: Duration = Duration::from_millis(50);
const PROBE_ANSWER_INTERVAL: Duration = Duration::from_millis(250);

// Upper bound on the total bytes buffered while reassembling one packet. A hostile shards_count
// could otherwise pin an arbitrarily large allocation for a packet whose remaining shards
// never arrive. 16 MiB covers realistic shard counts (default shard ~1.4 KiB) with headroom.
const UDP_MAX_REASSEMBLY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE;

fn socket_peek(socket: &Socket, buffer: &mut [u8]) -> ConResult<usize> {
    #[cfg(windows)]
    const FLAGS: c_int = 0x02 | 0x8000; // MSG_PEEK | MSG_PARTIAL
    #[cfg(not(windows))]
    const FLAGS: c_int = 0x02 | 0x20; // MSG_PEEK | MSG_TRUNC

    let buffer =
        MaybeUninitSlice::new(unsafe { &mut *(ptr::from_mut(buffer) as *mut [MaybeUninit<u8>]) });
    // NB: Using the non vectored call doesn't seem to work
    Ok(socket
        .recv_vectored_with_flags(&mut [buffer], FLAGS)
        .handle_try_again()?
        .0)
}

pub fn bind(
    local_port: u16,
    peer_addr: SocketAddr,
    android_net_handle: Option<u64>,
) -> Result<UdpSocket> {
    let peer_addr = canonicalize_socket_addr(peer_addr);

    let (socket, local_addr) = match peer_addr {
        SocketAddr::V4(_) => (
            Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?,
            SockAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, local_port)),
        ),
        SocketAddr::V6(_) => {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_only_v6(true)?;
            (
                socket,
                SockAddr::from(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, local_port, 0, 0)),
            )
        }
    };

    #[cfg(target_os = "android")]
    if let Some(net_handle) = android_net_handle {
        use std::os::fd::AsRawFd;

        crate::bind_socket_to_android_network(socket.as_raw_fd(), net_handle)?;
    }
    #[cfg(not(target_os = "android"))]
    let _ = android_net_handle;

    socket.bind(&local_addr)?;
    socket.connect(&SockAddr::from(peer_addr))?;

    Ok(socket.into())
}

pub fn probe_peer(socket: &UdpSocket, timeout: Duration) -> Result<bool> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let deadline = Instant::now() + timeout;
    let mut next_probe_instant = Instant::now();
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        if Instant::now() >= next_probe_instant {
            socket.send(PROBE_PACKET).ok();
            next_probe_instant = Instant::now() + PROBE_SEND_INTERVAL;
        }

        if let Ok(size) = socket.recv(&mut buffer)
            && &buffer[..size] == PROBE_ACK_PACKET
        {
            return Ok(true);
        }
    }

    Ok(false)
}

pub fn answer_probes(socket: &UdpSocket, timeout: Duration) -> Result<()> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let peek_socket = SockRef::from(socket);
    let mut deadline = Instant::now() + timeout;
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        let Ok(size) = socket_peek(&peek_socket, &mut buffer) else {
            continue;
        };

        if buffer.get(..size) != Some(PROBE_PACKET) {
            break;
        }

        socket.recv(&mut buffer).ok();
        socket.send(PROBE_ACK_PACKET).ok();

        deadline = deadline.min(Instant::now() + PROBE_ANSWER_INTERVAL);
    }

    Ok(())
}

pub struct MultiplexedUdpWriter {
    inner: Arc<UdpSocket>,
    max_packet_size: usize,
    #[cfg(windows)]
    segmentation: std::sync::atomic::AtomicBool,
}

#[cfg(windows)]
mod segmentation {
    use super::{SHARD_PREFIX_SIZE, ShardPrefix, UdpSocket};
    use std::{
        io::{self, IoSlice},
        os::windows::io::AsRawSocket,
        sync::atomic::{AtomicBool, Ordering},
    };
    use windows_sys::Win32::Networking::WinSock::{
        IPPROTO_UDP, SOCKET, UDP_SEND_MSG_SIZE, WSAEMSGSIZE, setsockopt,
    };

    const MAX_DATAGRAM: usize = 65_507;
    const MAX_BATCH: usize = 16;

    pub(super) fn enable(socket: &UdpSocket, size: usize) -> AtomicBool {
        if size > MAX_DATAGRAM / 2 {
            return AtomicBool::new(false);
        }

        let size = size as u32;
        // The socket is live and Winsock reads one DWORD synchronously. Older systems reject it.
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as SOCKET,
                IPPROTO_UDP,
                UDP_SEND_MSG_SIZE,
                (&raw const size).cast(),
                size_of::<u32>() as i32,
            )
        };

        AtomicBool::new(result == 0)
    }

    pub(super) fn send(
        enabled: &AtomicBool,
        packet_size: usize,
        stream_id: u16,
        packet_index: u32,
        payload: &[u8],
        mut send_vectored: impl FnMut(&[IoSlice<'_>]) -> io::Result<usize>,
    ) -> io::Result<()> {
        let tile = packet_size - SHARD_PREFIX_SIZE;
        let shards_count = payload.len().div_ceil(tile);
        let mut limit = MAX_BATCH.min(MAX_DATAGRAM / packet_size);
        let mut first = 0;

        while first < shards_count {
            let count = limit.min(shards_count - first);
            let mut prefixes = [[0; SHARD_PREFIX_SIZE]; MAX_BATCH];
            let mut slices = [IoSlice::new(&[]); MAX_BATCH * 2];
            let start = first * tile;
            let end = payload.len().min(start + count * tile);
            for (i, (prefix, data)) in prefixes
                .iter_mut()
                .zip(payload[start..end].chunks(tile))
                .enumerate()
            {
                ShardPrefix {
                    stream_id,
                    packet_index,
                    shards_count,
                    shard_index: first + i,
                }
                .write(prefix);
                slices[2 * i] = IoSlice::new(prefix);
                slices[2 * i + 1] = IoSlice::new(data);
            }

            match send_vectored(&slices[..2 * count]) {
                Ok(n) if n == end - start + count * SHARD_PREFIX_SIZE => first += count,
                Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
                // WSAEMSGSIZE guarantees nothing was sent. Never replay accepted batches.
                Err(e) if count > 1 && e.raw_os_error() == Some(WSAEMSGSIZE) => {
                    enabled.store(false, Ordering::Relaxed);
                    limit = 1;
                }
                Err(e) => return Err(e),
            }
        }

        Ok(())
    }
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut [u8]) -> Result<()> {
        #[cfg(windows)]
        if buffer.len() > self.max_packet_size
            && self.segmentation.load(std::sync::atomic::Ordering::Relaxed)
        {
            let socket = SockRef::from(self.inner.as_ref());
            return Ok(segmentation::send(
                &self.segmentation,
                self.max_packet_size,
                stream_id,
                packet_index,
                &buffer[SHARD_PREFIX_SIZE..],
                |slices| socket.send_vectored(slices),
            )?);
        }

        super::send_sharded(
            buffer,
            SHARD_PREFIX_SIZE,
            self.max_packet_size,
            stream_id,
            packet_index,
            |shard| {
                if self.inner.send(shard)? != shard.len() {
                    return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
                }

                Ok(())
            },
        )
    }
}

struct InProgressPacket {
    buffer: Vec<u8>,
    final_len: usize,
    received: Vec<bool>,
    remaining: usize,
}

pub struct MultiplexedUdpReader {
    inner: Arc<UdpSocket>,
    datagram: Box<[u8]>,
    #[cfg(any(target_os = "android", target_os = "linux"))]
    batch_enabled: bool,
    assembly: UdpAssembly,
}

struct UdpAssembly {
    max_packet_size: usize,
    in_progress_packets: HashMap<u16, HashMap<u32, InProgressPacket>>,
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        #[cfg(any(target_os = "android", target_os = "linux"))]
        if self.batch_enabled {
            return self.recv_batch(stream_queues);
        }

        self.recv_one(stream_queues)
    }
}

impl MultiplexedUdpReader {
    fn recv_one(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let size = self.inner.recv(&mut self.datagram).handle_try_again()?;
        self.assembly
            .process(stream_queues, [&self.datagram[..size]])
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn recv_batch(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        use std::os::fd::AsRawFd;

        const LIMIT: usize = 8;
        // The extra byte makes even a truncated oversized datagram fail the normal size check.
        let stride = self.assembly.max_packet_size + 1;
        let count = LIMIT.min(self.datagram.len() / stride);
        let mut slots = self.datagram.chunks_exact_mut(stride);
        let mut vectors: [_; LIMIT] = std::array::from_fn(|_| {
            let slot = slots.next().unwrap_or_default();
            libc::iovec {
                iov_base: slot.as_mut_ptr().cast(),
                iov_len: slot.len(),
            }
        });
        let mut messages: [_; LIMIT] = std::array::from_fn(|i| {
            // SAFETY: The unused fields are integer lengths, flags and nullable pointers.
            let mut message: libc::mmsghdr = unsafe { std::mem::zeroed() };
            message.msg_hdr.msg_iov = &mut vectors[i];
            message.msg_hdr.msg_iovlen = 1;
            message
        });

        // SAFETY: Each descriptor points to one disjoint slot and both arrays outlive the call.
        // Keep SO_RCVTIMEO for the first message; never wait for more to fill the batch.
        let received = unsafe {
            libc::recvmmsg(
                self.inner.as_raw_fd(),
                messages.as_mut_ptr(),
                count as _,
                libc::MSG_WAITFORONE as _,
                ptr::null_mut(),
            )
        };
        if received < 0 {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EPERM | libc::EOPNOTSUPP)
            ) {
                self.batch_enabled = false;
                return self.recv_one(stream_queues);
            }

            return Err(error).handle_try_again();
        }

        let datagrams = self
            .datagram
            .chunks_exact(stride)
            .zip(&messages[..received as usize])
            .map(|(slot, message)| &slot[..message.msg_len as usize]);
        self.assembly.process(stream_queues, datagrams)
    }
}

impl UdpAssembly {
    fn process<'a>(
        &mut self,
        stream_queues: &HashMap<u16, StreamRecvQueues>,
        datagrams: impl IntoIterator<Item = &'a [u8]>,
    ) -> ConResult {
        let mut accepted = false;
        for datagram in datagrams {
            // All messages have already left the socket, including those after an invalid shard.
            accepted |= self.accept(stream_queues, datagram);
        }

        if accepted {
            Ok(())
        } else {
            alvr_common::try_again()
        }
    }

    fn accept(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>, datagram: &[u8]) -> bool {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;
        let size = datagram.len();
        if size < SHARD_PREFIX_SIZE || size > self.max_packet_size {
            return false;
        }

        let ShardPrefix {
            stream_id,
            packet_index,
            shards_count,
            shard_index,
        } = ShardPrefix::read(datagram);

        // Only the last shard may be short. Reject invalid geometry before recycling any buffer.
        if shard_index >= shards_count
            || (shard_index + 1 != shards_count && size != self.max_packet_size)
        {
            return false;
        }
        let Some(max_packet_bytes) = max_shard_data_size.checked_mul(shards_count) else {
            return false;
        };
        if max_packet_bytes > UDP_MAX_REASSEMBLY_BYTES {
            return false;
        }

        let Some(queues) = stream_queues.get(&stream_id) else {
            return false;
        };
        let in_progress_packets = self.in_progress_packets.entry(stream_id).or_default();

        let in_progress_packet = if let Some(packet) = in_progress_packets.get_mut(&packet_index) {
            packet
        } else if let Some(mut buffer) = queues.used_buffer_receiver.try_recv().ok().or_else(|| {
            // By default, try to dequeue a used buffer. In case none were found, recycle one of the
            // in progress packets, chances are these buffers are "dead" because one of their shards
            // has been dropped by the network.
            let idx = *in_progress_packets.iter().next()?.0;
            Some(in_progress_packets.remove(&idx).unwrap().buffer)
        }) {
            buffer.clear();
            buffer.reserve(SHARD_PREFIX_SIZE + max_packet_bytes);
            buffer.resize(SHARD_PREFIX_SIZE, 0);

            in_progress_packets
                .entry(packet_index)
                .or_insert(InProgressPacket {
                    buffer,
                    final_len: 0,
                    received: vec![false; shards_count],
                    remaining: shards_count,
                })
        } else {
            return false;
        };

        if in_progress_packet.received.len() != shards_count
            || in_progress_packet.received[shard_index]
        {
            return false;
        }

        let offset = shard_index * max_shard_data_size;
        let payload = &datagram[SHARD_PREFIX_SIZE..];
        in_progress_packet.buffer.spare_capacity_mut()[offset..offset + payload.len()]
            .write_copy_of_slice(payload);
        if shard_index + 1 == shards_count {
            in_progress_packet.final_len = offset + size;
        }

        in_progress_packet.received[shard_index] = true;
        in_progress_packet.remaining -= 1;
        if in_progress_packet.remaining == 0 {
            if let Some(mut packet) = in_progress_packets.remove(&packet_index) {
                // SAFETY: The zeroed prefix and every distinct, size-checked tile through the last are initialized.
                unsafe { packet.buffer.set_len(packet.final_len) };

                queues
                    .packet_queue
                    .send(ReconstructedPacket {
                        index: packet_index,
                        buffer: packet.buffer,
                    })
                    .ok();
            }

            // Discard older in-progress packets
            while let Some((idx, _)) = in_progress_packets
                .iter()
                .find(|(idx, _)| super::wrapping_cmp(**idx, packet_index) == Ordering::Less)
            {
                let idx = *idx; // fix borrow rule
                let packet = in_progress_packets.remove(&idx).unwrap();

                // Recycle buffer
                queues.used_buffer_sender.send(packet.buffer).ok();
            }
        }

        true
    }
}

pub fn split_multiplexed(
    socket: UdpSocket,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedUdpWriter, MultiplexedUdpReader)> {
    crate::configure_socket(&SockRef::from(&socket), config, SocketTransport::Udp)?;
    let socket = Arc::new(socket);

    let writer = MultiplexedUdpWriter {
        inner: Arc::clone(&socket),
        max_packet_size: config.max_packet_size,
        #[cfg(windows)]
        segmentation: segmentation::enable(&socket, config.max_packet_size),
    };

    let reader = MultiplexedUdpReader {
        inner: socket,
        // Scalar reads need room for oversized shards to avoid Winsock WSAEMSGSIZE.
        datagram: vec![0; u16::MAX as usize].into_boxed_slice(),
        #[cfg(any(target_os = "android", target_os = "linux"))]
        batch_enabled: config.max_packet_size < u16::MAX as usize / 2,
        assembly: UdpAssembly {
            max_packet_size: config.max_packet_size,
            in_progress_packets: HashMap::new(),
        },
    };

    Ok((writer, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use alvr_packets::VIDEO;
    use alvr_session::{SocketBufferConfig, SocketBufferSize};
    use std::{net::UdpSocket, sync::mpsc, time::Duration};

    fn test_config(max_packet_size: usize) -> SocketConnectionConfig {
        SocketConnectionConfig {
            timeout: Duration::from_secs(2),
            buffer_config: SocketBufferConfig {
                send_size_bytes: SocketBufferSize::Default,
                recv_size_bytes: SocketBufferSize::Default,
            },
            max_packet_size,
            dscp: None,
        }
    }

    fn make_pair() -> (MultiplexedUdpReader, UdpSocket) {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client.connect(server.local_addr().unwrap()).unwrap();
        let (_, reader) = split_multiplexed(server, &test_config(64)).unwrap();
        (reader, client)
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
        out[SHARD_PREFIX_SIZE..].copy_from_slice(payload);
        out
    }

    fn make_queue(max_buffers: usize) -> (StreamRecvQueues, mpsc::Receiver<ReconstructedPacket>) {
        let (packet_tx, packet_rx) = mpsc::channel();
        let (used_tx, used_rx) = mpsc::channel();
        for _ in 0..max_buffers {
            used_tx.send(vec![]).unwrap();
        }
        (
            StreamRecvQueues {
                used_buffer_sender: used_tx,
                used_buffer_receiver: used_rx,
                packet_queue: packet_tx,
            },
            packet_rx,
        )
    }

    fn expect_try_again(res: ConResult) {
        match res {
            Err(ConnectionError::TryAgain(_)) => {}
            Err(e) => panic!("expected TryAgain, got {}", e.to_string()),
            Ok(()) => panic!("expected TryAgain, got Ok"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn segmented_send_matches_scalar_shards_even_after_rejected_batch() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE;

        let payload: Vec<_> = (0..(35 * 1386 + 19)).map(|i| i as u8).collect();
        let mut buffer = vec![0; SHARD_PREFIX_SIZE];
        buffer.extend_from_slice(&payload);
        let mut expected = Vec::new();
        crate::send_sharded(&mut buffer, SHARD_PREFIX_SIZE, 1400, VIDEO, 42, |shard| {
            expected.push(shard.to_vec());
            Ok(())
        })
        .unwrap();

        for reject_second in [false, true] {
            let enabled = AtomicBool::new(true);
            let mut received = Vec::new();
            let mut rejected = false;
            segmentation::send(&enabled, 1400, VIDEO, 42, &payload, |slices| {
                if rejected {
                    assert_eq!(slices.len(), 2);
                } else if reject_second && !received.is_empty() {
                    rejected = true;
                    return Err(std::io::Error::from_raw_os_error(WSAEMSGSIZE));
                }
                let bytes: Vec<_> = slices.iter().flat_map(|s| s.iter().copied()).collect();
                received.extend(bytes.chunks(1400).map(<[u8]>::to_vec));
                Ok(bytes.len())
            })
            .unwrap();

            assert_eq!(received, expected);
            assert_eq!(enabled.load(Ordering::Relaxed), !reject_second);
            assert_eq!(rejected, reject_second);
        }
    }

    #[cfg(windows)]
    #[test]
    fn segmented_send_does_not_retry_ambiguous_failures() {
        for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::WriteZero] {
            let mut calls = 0;
            let result = segmentation::send(
                &std::sync::atomic::AtomicBool::new(true),
                1400,
                VIDEO,
                42,
                &[1; 3000],
                |_| {
                    calls += 1;
                    if kind == std::io::ErrorKind::WriteZero {
                        Ok(1)
                    } else {
                        Err(kind.into())
                    }
                },
            );
            assert_eq!(result.unwrap_err().kind(), kind);
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn udp_assembles_valid_tile_geometry_with_zeroed_hidden_prefix() {
        let (mut reader, client) = make_pair();
        let (queues, packet_rx) = make_queue(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, queues);

        // max_shard_data_size = 64 - SHARD_PREFIX_SIZE = 50
        client
            .send(&encode_shard(VIDEO, 3, 2, 0, &[7u8; 50]))
            .unwrap();
        reader.recv(&stream_queues).unwrap();
        client.send(&encode_shard(VIDEO, 3, 2, 1, b"tail")).unwrap();
        reader.recv(&stream_queues).unwrap();

        let packet = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(packet.index, 3);
        assert_eq!(
            &packet.buffer[..SHARD_PREFIX_SIZE],
            &[0u8; SHARD_PREFIX_SIZE]
        );
        assert_eq!(
            &packet.buffer[SHARD_PREFIX_SIZE..SHARD_PREFIX_SIZE + 50],
            &[7u8; 50]
        );
        assert_eq!(&packet.buffer[SHARD_PREFIX_SIZE + 50..], b"tail");
    }

    #[test]
    fn udp_rejects_short_non_last_shard_then_assembles_valid_retry() {
        let (mut reader, client) = make_pair();
        let (queues, packet_rx) = make_queue(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, queues);

        // A short non-last shard (5 B instead of 50 B) breaks the tile grid: it is consumed
        // and dropped without touching reconstruction state.
        client
            .send(&encode_shard(VIDEO, 5, 2, 0, b"short"))
            .unwrap();
        expect_try_again(reader.recv(&stream_queues));

        // Same packet index, proper tiles: must still assemble cleanly.
        client
            .send(&encode_shard(VIDEO, 5, 2, 0, &[9u8; 50]))
            .unwrap();
        reader.recv(&stream_queues).unwrap();
        client.send(&encode_shard(VIDEO, 5, 2, 1, b"end")).unwrap();
        reader.recv(&stream_queues).unwrap();

        let packet = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            &packet.buffer[..SHARD_PREFIX_SIZE],
            &[0u8; SHARD_PREFIX_SIZE]
        );
        assert_eq!(
            &packet.buffer[SHARD_PREFIX_SIZE..SHARD_PREFIX_SIZE + 50],
            &[9u8; 50]
        );
        assert_eq!(&packet.buffer[SHARD_PREFIX_SIZE + 50..], b"end");
    }

    #[test]
    fn udp_final_first_ignores_duplicates_and_inconsistent_counts() {
        let (mut reader, client) = make_pair();
        let (queues, packet_rx) = make_queue(1);
        let streams = HashMap::from([(VIDEO, queues)]);

        client.send(&encode_shard(VIDEO, 7, 3, 2, b"end")).unwrap();
        reader.recv(&streams).unwrap();
        for shard in [
            encode_shard(VIDEO, 7, 3, 2, b"duplicate"),
            encode_shard(VIDEO, 7, 4, 3, b"wrong count"),
        ] {
            client.send(&shard).unwrap();
            expect_try_again(reader.recv(&streams));
        }

        client.send(&encode_shard(VIDEO, 7, 3, 0, &[1; 50])).unwrap();
        reader.recv(&streams).unwrap();
        assert!(packet_rx.try_recv().is_err());
        client.send(&encode_shard(VIDEO, 7, 3, 1, &[2; 50])).unwrap();
        reader.recv(&streams).unwrap();

        let packet = packet_rx.try_recv().unwrap();
        let mut expected = vec![0; SHARD_PREFIX_SIZE];
        expected.extend_from_slice(&[1; 50]);
        expected.extend_from_slice(&[2; 50]);
        expected.extend_from_slice(b"end");
        assert_eq!(packet.buffer, expected);
    }

    #[test]
    fn udp_invalid_datagrams_do_not_evict_a_pending_packet() {
        let (mut reader, client) = make_pair();
        let (queues, packet_rx) = make_queue(1);
        let streams = HashMap::from([(VIDEO, queues)]);

        client.send(&encode_shard(VIDEO, 8, 2, 0, &[3; 50])).unwrap();
        reader.recv(&streams).unwrap();
        for shard in [
            vec![0; SHARD_PREFIX_SIZE - 1],
            encode_shard(VIDEO, 9, 0, 0, b""),
            encode_shard(VIDEO, 9, 2, 2, b""),
            encode_shard(VIDEO, 9, 2, 0, &[4; 51]),
            encode_shard(VIDEO, 8, 2, 1, &[4; 8192]),
        ] {
            client.send(&shard).unwrap();
            expect_try_again(reader.recv(&streams));
        }

        client.send(&encode_shard(VIDEO, 8, 2, 1, b"")).unwrap();
        reader.recv(&streams).unwrap();
        let packet = packet_rx.try_recv().unwrap();
        assert_eq!(packet.index, 8);
        assert_eq!(&packet.buffer[SHARD_PREFIX_SIZE..], &[3; 50]);
    }

    #[test]
    fn udp_burst_keeps_valid_shards_after_rejected_and_completed_packets() {
        let burst = [
            vec![],
            encode_shard(VIDEO, 7, 1, 0, &[9; 400]),
            encode_shard(VIDEO, 8, 2, 1, b"end"),
            encode_shard(VIDEO, 8, 2, 1, b"duplicate"),
            encode_shard(VIDEO + 1, 3, 1, 0, b"other"),
            encode_shard(VIDEO, 8, 2, 0, &[1; 50]),
        ];
        for replay in [true, false] {
            let (mut reader, client) = make_pair();
            let (video, video_rx) = make_queue(1);
            let (other, other_rx) = make_queue(1);
            let streams = HashMap::from([(VIDEO, video), (VIDEO + 1, other)]);

            let video = if replay {
                reader
                    .assembly
                    .process(&streams, burst.iter().map(Vec::as_slice))
                    .unwrap();
                video_rx.try_recv().unwrap()
            } else {
                for shard in &burst {
                    client.send(shard).unwrap();
                }

                // Delivery can take any number of polls, including one per datagram.
                burst
                    .iter()
                    .find_map(|_| {
                        match reader.recv(&streams) {
                            Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                            Err(e) => panic!("UDP receive failed: {e}"),
                        }
                        video_rx.try_recv().ok()
                    })
                    .unwrap()
            };

            assert_eq!(video.index, 8);
            assert_eq!(
                &video.buffer[SHARD_PREFIX_SIZE..SHARD_PREFIX_SIZE + 50],
                &[1; 50]
            );
            assert_eq!(&video.buffer[SHARD_PREFIX_SIZE + 50..], b"end");
            assert_eq!(
                &other_rx.try_recv().unwrap().buffer[SHARD_PREFIX_SIZE..],
                b"other"
            );
        }
    }

    #[test]
    fn udp_idle_timeout_does_not_disable_reception() {
        let (mut reader, client) = make_pair();
        let (queues, rx) = make_queue(1);
        let streams = HashMap::from([(VIDEO, queues)]);
        reader
            .inner
            .set_read_timeout(Some(Duration::from_millis(25)))
            .unwrap();
        expect_try_again(reader.recv(&streams));
        client.send(&encode_shard(VIDEO, 9, 1, 0, b"solo")).unwrap();
        reader.recv(&streams).unwrap();
        assert_eq!(&rx.try_recv().unwrap().buffer[SHARD_PREFIX_SIZE..], b"solo");
    }

    #[test]
    fn udp_rejects_shards_count_over_budget() {
        let (mut reader, client) = make_pair();
        let (queues, packet_rx) = make_queue(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO, queues);

        // 50 B * 400_000 > 16 MiB reassembly budget: datagram consumed, nothing allocated.
        client
            .send(&encode_shard(VIDEO, 9, 400_000, 0, b"x"))
            .unwrap();
        expect_try_again(reader.recv(&stream_queues));
        assert!(packet_rx.try_recv().is_err());
    }
}
