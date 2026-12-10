use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::canonicalize_socket_addr;
use alvr_common::{ConResult, HandleTryAgain, ToCon, anyhow::Result};
use alvr_session::SocketTransport;
use socket2::{Domain, MaybeUninitSlice, Protocol, SockAddr, SockRef, Socket, Type};
use std::ffi::c_int;
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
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
    inner: Arc<Socket>,
    max_packet_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut Vec<u8>) -> Result<()> {
        super::send_sharded(
            buffer,
            SHARD_PREFIX_SIZE,
            self.max_packet_size,
            stream_id,
            packet_index,
            |shard| {
                self.inner.send(shard)?;

                Ok(())
            },
        )
    }
}

// We need to store the size seaparately because we use use the buffer as unallocated memory and
// the capacity cannot be set precisely.
// Note: Why do we need to keep space for the prefix in the final buffer?
// UDP works with discrete packets, reading must be done in a single call. There is no way to
// preemptively discard the bytes of the prefix.
struct InProgressPacket {
    buffer: Vec<u8>,    // contains the prefix
    buffer_size: usize, // size of the packet counting prefix
    shards_count: usize,
    received_shard_indices: HashSet<usize>,
}

pub struct MultiplexedUdpReader {
    inner: Arc<Socket>,
    max_packet_size: usize,
    in_progress_packets: HashMap<u16, HashMap<u32, InProgressPacket>>,
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;

        let discard_and_try_again = move |socket: &Socket| {
            // Reading with any sized buffer (even 0) will consume the whole datagram
            socket.recv(&mut []).ok();
            alvr_common::try_again()
        };

        let mut prefix_bytes = [0; SHARD_PREFIX_SIZE];
        let peek_size = socket_peek(&self.inner, &mut prefix_bytes)?;
        if peek_size < SHARD_PREFIX_SIZE {
            return discard_and_try_again(&self.inner);
        }

        // The values obtained from the prefix (stream ID, packet index, shards count, shard index)
        // could be corrupted somehow. This method has safety checks against corrupted values and
        // the relative packet would be discarded.
        let ShardPrefix {
            stream_id,
            packet_index,
            shards_count: maybe_shards_count,
            shard_index,
        } = ShardPrefix::read(&prefix_bytes);

        if maybe_shards_count == 0 {
            return discard_and_try_again(&self.inner);
        }

        let Some(max_packet_bytes) = max_shard_data_size.checked_mul(maybe_shards_count) else {
            return discard_and_try_again(&self.inner);
        };
        if max_packet_bytes > UDP_MAX_REASSEMBLY_BYTES {
            return discard_and_try_again(&self.inner);
        }

        let Some(queues) = stream_queues.get(&stream_id) else {
            return discard_and_try_again(&self.inner);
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
            // The first shard prefix will dictate the actual number of shards of the packet. The
            // reserved capacity is an upper bound: we don't know yet the exact size, the last
            // shard could be smaller than max_shard_data_size
            buffer.clear();
            buffer.reserve(SHARD_PREFIX_SIZE + max_packet_bytes);

            in_progress_packets
                .entry(packet_index)
                .or_insert(InProgressPacket {
                    buffer,
                    buffer_size: 0,
                    shards_count: maybe_shards_count,
                    // todo: find a way to skipping this allocation
                    received_shard_indices: HashSet::with_capacity(maybe_shards_count),
                })
        } else {
            // This branch may be hit in case the thread related to the stream hangs for some reason
            return discard_and_try_again(&self.inner);
        };

        if maybe_shards_count != in_progress_packet.shards_count
            || shard_index >= in_progress_packet.shards_count
            || in_progress_packet
                .received_shard_indices
                .contains(&shard_index)
        {
            return discard_and_try_again(&self.inner);
        }

        // Note: there is no prefix offset, since we want to write the prefix too.
        let packet_start_index = shard_index * max_shard_data_size;

        // Note: this is a MaybeUninit slice. Cap the recv window to one tile (prefix + a full
        // shard) so an oversize datagram is truncated by the kernel instead of overflowing the
        // tile grid.
        let tile_len = SHARD_PREFIX_SIZE + max_shard_data_size;
        let sub_buffer =
            &mut in_progress_packet.buffer.spare_capacity_mut()[packet_start_index..][..tile_len];

        // Safety: bound checks lead from the previous code
        let overwritten_data_backup: [_; SHARD_PREFIX_SIZE] =
            sub_buffer[..SHARD_PREFIX_SIZE].try_into().unwrap();

        // This call should never fail because the peek call succeded before.
        // Note: in unexpected circumstances, here .to_con() is used not to emit TryAgain, which
        // would mess with the state of the code. The connection would need to be closed instead.
        // NB: the received_size contains the prefix
        let received_size = self.inner.recv(sub_buffer).to_con()?;

        // Shard geometry: send_sharded tiles every non-last shard at exactly
        // max_shard_data_size bytes, so a short/long non-last shard (or a truncated hostile
        // datagram) cannot line up with the tile grid. Drop it together with the overlap we
        // just wrote over the previous tile, leaving reconstruction state untouched.
        let is_last_shard = shard_index + 1 == in_progress_packet.shards_count;
        let tile_size = SHARD_PREFIX_SIZE + max_shard_data_size;
        if received_size < SHARD_PREFIX_SIZE || (!is_last_shard && received_size != tile_size) {
            sub_buffer[..SHARD_PREFIX_SIZE].copy_from_slice(&overwritten_data_backup);
            return alvr_common::try_again();
        }

        if shard_index == 0 {
            // The hidden prefix region is not payload; publish zeros rather than the
            // uninitialized spare capacity this buffer may have been recycled with.
            sub_buffer[..SHARD_PREFIX_SIZE].fill(MaybeUninit::new(0u8));
        } else {
            // Restore backed up bytes (the prefix overlaps the previous tile's tail)
            sub_buffer[..SHARD_PREFIX_SIZE].copy_from_slice(&overwritten_data_backup);
        }

        in_progress_packet.buffer_size = usize::max(
            in_progress_packet.buffer_size,
            packet_start_index + received_size,
        );

        in_progress_packet
            .received_shard_indices
            .insert(shard_index);

        // Check if packet is complete (and not dummy) and send
        if in_progress_packet.received_shard_indices.len() == in_progress_packet.shards_count {
            if let Some(mut packet) = in_progress_packets.remove(&packet_index) {
                // All writing was done to uninit capacity, here we set the final buffer length
                unsafe { packet.buffer.set_len(packet.buffer_size) };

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

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: UdpSocket,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedUdpWriter, MultiplexedUdpReader)> {
    let socket = Arc::new(Socket::from(socket));
    crate::configure_socket(&socket, config, SocketTransport::Udp)?;

    let writer = MultiplexedUdpWriter {
        inner: Arc::clone(&socket),
        max_packet_size: config.max_packet_size,
    };

    let reader = MultiplexedUdpReader {
        inner: socket,
        max_packet_size: config.max_packet_size,
        in_progress_packets: HashMap::new(),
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
        client.send(&encode_shard(VIDEO, 3, 2, 1, b"tail")).unwrap();

        reader.recv(&stream_queues).unwrap();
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
        client.send(&encode_shard(VIDEO, 5, 2, 1, b"end")).unwrap();

        reader.recv(&stream_queues).unwrap();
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
