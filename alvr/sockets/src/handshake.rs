use crate::{
    CLIENT_PORT,
    tcp::{accept_from_server, bind, connect_to_client},
};
use alvr_common::{ConResult, HandleTryAgain, ToCon, anyhow::Result, con_bail};
use bincode::config;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    mem,
    net::{SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

// Upper bound for a single handshake frame (payload + prefix). The handshake only carries
// small negotiation packets plus StreamConfigPacket's full-session JSON; 1 MiB is generous
// and keeps a hostile peer from forcing an unbounded allocation or a runaway decode.
const HANDSHAKE_MAX_PAYLOAD_SIZE: usize = 1024 * 1024; // 1 MiB

// This corresponds to the length of the payload
const FRAMED_PREFIX_LENGTH: usize = mem::size_of::<u32>();

fn framed_send<S: Serialize>(
    socket: &mut TcpStream,
    buffer: &mut Vec<u8>,
    packet: &S,
) -> Result<()> {
    buffer.resize(FRAMED_PREFIX_LENGTH, 0);

    let encoded_size = bincode::serde::encode_into_std_write(packet, buffer, config::standard())?;

    buffer[0..FRAMED_PREFIX_LENGTH].copy_from_slice(&(encoded_size as u32).to_le_bytes());

    socket.write_all(buffer)?;

    Ok(())
}

fn framed_recv<R: DeserializeOwned>(
    socket: &mut TcpStream,
    buffer: &mut Vec<u8>,
    recv_cursor: &mut Option<usize>,
    timeout: Duration,
) -> ConResult<R> {
    let deadline = Instant::now() + timeout;

    let recv_cursor_ref = if let Some(cursor) = recv_cursor {
        cursor
    } else {
        let mut payload_size_bytes = [0; FRAMED_PREFIX_LENGTH];

        loop {
            let count = socket.peek(&mut payload_size_bytes).handle_try_again()?;
            if count == FRAMED_PREFIX_LENGTH {
                break;
            } else if count == 0 {
                con_bail!("Connection closed by peer");
            } else if Instant::now() > deadline {
                return alvr_common::try_again();
            }
        }

        let payload_size = u32::from_le_bytes(payload_size_bytes) as usize;
        if payload_size > HANDSHAKE_MAX_PAYLOAD_SIZE {
            con_bail!("Handshake frame too large: {payload_size} bytes");
        }

        let size = FRAMED_PREFIX_LENGTH + payload_size;
        buffer.resize(size, 0);

        recv_cursor.insert(0)
    };

    loop {
        let count = socket
            .read(&mut buffer[*recv_cursor_ref..])
            .handle_try_again()?;
        if count == 0 {
            con_bail!("Connection closed by peer");
        }

        *recv_cursor_ref += count;

        if *recv_cursor_ref == buffer.len() {
            break;
        } else if Instant::now() > deadline {
            return alvr_common::try_again();
        }
    }

    let (packet, _) = bincode::serde::decode_from_slice(
        &buffer[FRAMED_PREFIX_LENGTH..],
        config::standard().with_limit::<HANDSHAKE_MAX_PAYLOAD_SIZE>(),
    )
    .to_con()?;

    *recv_cursor = None;

    Ok(packet)
}

pub fn get_server_listener(timeout: Duration) -> Result<TcpListener> {
    let listener = bind(timeout, CLIENT_PORT)?;

    Ok(listener)
}

pub struct HandshakeConnection {
    pub(crate) inner: TcpStream,
}

pub enum PeerType<'a> {
    AnyClient(Vec<SocketAddr>),
    Server(&'a TcpListener),
}

impl HandshakeConnection {
    pub fn connect_to(timeout: Duration, peer: PeerType<'_>) -> ConResult<(Self, SocketAddr)> {
        let (socket, peer_addr) = match peer {
            PeerType::AnyClient(addrs) => connect_to_client(timeout, &addrs)?,
            PeerType::Server(listener) => accept_from_server(listener, None, timeout)?,
        };

        Ok((Self { inner: socket }, peer_addr))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(crate::canonicalize_socket_addr(self.inner.local_addr()?))
    }

    pub fn send<S: Serialize>(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut vec![], packet)
    }

    pub fn recv<R: DeserializeOwned>(&mut self, timeout: Duration) -> ConResult<R> {
        framed_recv(&mut self.inner, &mut vec![], &mut None, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_bincode_limit_accepts_normal_rejects_oversize() {
        let payload = vec![7u8; 1024];
        let encoded = bincode::serde::encode_to_vec(&payload, config::standard()).unwrap();

        // The real handshake cap accepts a normal negotiation payload.
        let (decoded, _) = bincode::serde::decode_from_slice::<Vec<u8>, _>(
            &encoded,
            config::standard().with_limit::<HANDSHAKE_MAX_PAYLOAD_SIZE>(),
        )
        .unwrap();
        assert_eq!(decoded, payload);

        // A tighter limit rejects the same bytes, proving the decode cap is enforced.
        assert!(
            bincode::serde::decode_from_slice::<Vec<u8>, _>(
                &encoded,
                config::standard().with_limit::<128>()
            )
            .is_err()
        );
    }
}
