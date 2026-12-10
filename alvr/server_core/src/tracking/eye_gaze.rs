use alvr_common::{
    anyhow::Result,
    glam::{Quat, Vec3},
};
use rosc::{OscPacket, OscType};
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, UdpSocket},
    time::{Duration, Instant},
};

const GAZE_ADDRESS: &str = "/alvr/eye/combined/v1";
const VRCHAT_GAZE_ADDRESS: &str = "/tracking/eye/LeftRightVec";
const MAX_SAMPLE_AGE: Duration = Duration::from_millis(100);
const SEQUENCE_RESET_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_DATAGRAM_SIZE: usize = 256;
const MAX_PACKETS_PER_POLL: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EyeGazeUpdate {
    NoSample,
    Invalid,
    Sample {
        orientation: Quat,
        expires_at: Instant,
    },
}

impl EyeGazeUpdate {
    pub(super) fn from_headset(orientation: Option<Quat>, now: Instant) -> Self {
        match orientation.and_then(normalize_forward) {
            Some(orientation) => Self::Sample {
                orientation,
                expires_at: now + MAX_SAMPLE_AGE,
            },
            None => Self::Invalid,
        }
    }

    pub(super) fn orientation(self) -> Option<Quat> {
        match self {
            Self::Sample { orientation, .. } => Some(orientation),
            _ => None,
        }
    }
}

fn normalize_forward(orientation: Quat) -> Option<Quat> {
    let length_squared = orientation.length_squared();
    if !length_squared.is_finite() || length_squared <= f32::EPSILON {
        return None;
    }
    let orientation = orientation.normalize();
    ((orientation * Vec3::NEG_Z).z < -f32::EPSILON).then_some(orientation)
}

fn vrchat_gaze(args: &[OscType], now: Instant) -> Option<EyeGazeUpdate> {
    let [
        OscType::Float(lx),
        OscType::Float(ly),
        OscType::Float(lz),
        OscType::Float(rx),
        OscType::Float(ry),
        OscType::Float(rz),
    ] = args
    else {
        return None;
    };

    // VRChat vectors point along +Z, while ALVR gaze points along -Z.
    let left = Vec3::new(*lx, *ly, -*lz).try_normalize()?;
    let right = Vec3::new(*rx, *ry, -*rz).try_normalize()?;
    if left.z >= -f32::EPSILON || right.z >= -f32::EPSILON {
        return None;
    }
    let direction = (left + right).try_normalize()?;
    Some(EyeGazeUpdate::Sample {
        orientation: Quat::from_rotation_arc(Vec3::NEG_Z, direction),
        // This format has no capture timestamp or tracking status.
        expires_at: now + MAX_SAMPLE_AGE,
    })
}

pub struct EyeGazeReceiver {
    socket: UdpSocket,
    accept_vrc_native: bool,
    last_packet: Option<(u32, Instant)>,
    last_tracking_timestamp: Option<Duration>,
    last_polled_at: Instant,
    discard_queued: bool,
}

impl EyeGazeReceiver {
    pub fn new(port: u16, accept_vrc_native: bool) -> Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))?;
        socket.set_nonblocking(true)?;

        Ok(Self {
            socket,
            accept_vrc_native,
            last_packet: None,
            last_tracking_timestamp: None,
            last_polled_at: Instant::now(),
            discard_queued: false,
        })
    }

    // Consume each observation once. Missing input must not refresh the foveation hold timer.
    pub fn receive(&mut self, tracking_timestamp: Duration) -> Result<EyeGazeUpdate> {
        if self
            .last_tracking_timestamp
            .is_some_and(|previous| tracking_timestamp <= previous)
        {
            return Ok(EyeGazeUpdate::NoSample);
        }
        self.last_tracking_timestamp = Some(tracking_timestamp);

        let now = Instant::now();
        // After a tracking stall, drain the socket before accepting fresh observations again.
        self.discard_queued |= now.duration_since(self.last_polled_at) > MAX_SAMPLE_AGE;
        self.last_polled_at = now;
        let mut gaze = EyeGazeUpdate::NoSample;
        // One extra byte lets us reject oversized datagrams even if recv truncates them.
        let mut buffer = [0; MAX_DATAGRAM_SIZE + 1];

        for _ in 0..MAX_PACKETS_PER_POLL {
            let size = match self.socket.recv(&mut buffer) {
                Ok(size) => size,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.discard_queued = false;

                    return Ok(gaze);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                // Windows reports an oversized datagram instead of returning truncated bytes.
                Err(error) if error.raw_os_error() == Some(10040) => continue,
                Err(error) => return Err(error.into()),
            };
            if self.discard_queued || size > MAX_DATAGRAM_SIZE {
                continue;
            }
            let Some(packet) = buffer.get(..size) else {
                continue;
            };
            // This endpoint accepts single messages, not scheduled or recursive OSC bundles.
            if packet.first() != Some(&b'/') {
                continue;
            }
            let Ok((remaining, OscPacket::Message(message))) = rosc::decoder::decode_udp(packet)
            else {
                continue;
            };
            if !remaining.is_empty() {
                continue;
            }
            if self.accept_vrc_native && message.addr == VRCHAT_GAZE_ADDRESS {
                if let Some(update) = vrchat_gaze(&message.args, now) {
                    gaze = update;
                }
                continue;
            }
            if message.addr != GAZE_ADDRESS {
                continue;
            }
            let [
                OscType::Int(sequence),
                OscType::Int(valid),
                OscType::Int(age_us),
                OscType::Float(x),
                OscType::Float(y),
                OscType::Float(z),
                OscType::Float(w),
            ] = message.args.as_slice()
            else {
                continue;
            };
            if !matches!(valid, 0 | 1)
                || *age_us < 0
                || Duration::from_micros(*age_us as u64) > MAX_SAMPLE_AGE
            {
                continue;
            }

            let update = if *valid == 1 {
                let Some(orientation) = normalize_forward(Quat::from_xyzw(*x, *y, *z, *w)) else {
                    continue;
                };
                EyeGazeUpdate::Sample {
                    orientation,
                    expires_at: now + (MAX_SAMPLE_AGE - Duration::from_micros(*age_us as u64)),
                }
            } else {
                EyeGazeUpdate::Invalid
            };
            // Interpret the OSC signed integer as the bit pattern of a wrapping u32 counter.
            let sequence = *sequence as u32;
            if let Some((previous, received_at)) = self.last_packet {
                let distance = sequence.wrapping_sub(previous);
                if distance == 0
                    || (now.duration_since(received_at) <= SEQUENCE_RESET_TIMEOUT
                        && distance >= 1 << 31)
                {
                    continue;
                }
            }

            self.last_packet = Some((sequence, now));
            gaze = update;
        }

        // Do not block head/controller tracking or use a potentially backlogged sample in a flood.
        self.discard_queued = true;

        Ok(EyeGazeUpdate::NoSample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosc::{OscBundle, OscMessage, OscTime};

    fn make_receiver_and_sender(
        accept_vrc_native: bool,
    ) -> (EyeGazeReceiver, UdpSocket, std::net::SocketAddr) {
        let receiver = EyeGazeReceiver::new(0, accept_vrc_native).unwrap();
        let addr = receiver.socket.local_addr().unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        (receiver, sender, addr)
    }

    fn send_gaze_packet(
        sender: &UdpSocket,
        addr: std::net::SocketAddr,
        sequence: i32,
        valid: i32,
        age_us: i32,
        quat: [f32; 4],
    ) {
        let packet = OscPacket::Message(OscMessage {
            addr: GAZE_ADDRESS.into(),
            args: vec![
                OscType::Int(sequence),
                OscType::Int(valid),
                OscType::Int(age_us),
                OscType::Float(quat[0]),
                OscType::Float(quat[1]),
                OscType::Float(quat[2]),
                OscType::Float(quat[3]),
            ],
        });
        let encoded = rosc::encoder::encode(&packet).unwrap();
        sender.send_to(&encoded, addr).unwrap();
    }

    fn wait_for_packet(socket: &UdpSocket) {
        let deadline = Instant::now() + Duration::from_millis(50);
        let mut buf = [0u8; 1];
        while Instant::now() < deadline {
            match socket.peek(&mut buf) {
                Ok(_) => return,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) if error.raw_os_error() == Some(10040) => return,
                Err(error) => panic!("unexpected peek error: {error}"),
            }
        }
        panic!("timed out waiting for loopback UDP packet");
    }

    #[test]
    fn receives_and_normalizes_valid_gaze() {
        let (mut receiver, sender, addr) = make_receiver_and_sender(false);
        let raw = Quat::from_rotation_y(0.25) * 2.0;
        send_gaze_packet(&sender, addr, 1, 1, 5_000, raw.to_array());
        wait_for_packet(&receiver.socket);

        let before_receive = Instant::now();
        let EyeGazeUpdate::Sample {
            orientation,
            expires_at,
        } = receiver.receive(Duration::from_millis(10)).unwrap()
        else {
            panic!("expected valid gaze");
        };
        let expected = Quat::from_rotation_y(0.25);
        assert!(orientation.abs_diff_eq(expected, 1e-5));
        let remaining = Duration::from_millis(95);
        assert!(expires_at >= before_receive + remaining);
        assert!(expires_at <= Instant::now() + remaining);

        assert_eq!(
            receiver.receive(Duration::from_millis(20)).unwrap(),
            EyeGazeUpdate::NoSample
        );
    }

    fn send_vrc_native_packet(sender: &UdpSocket, addr: std::net::SocketAddr, axes: [f32; 6]) {
        let packet = OscPacket::Message(OscMessage {
            addr: "/tracking/eye/LeftRightVec".into(),
            args: axes.into_iter().map(OscType::Float).collect(),
        });
        sender
            .send_to(&rosc::encoder::encode(&packet).unwrap(), addr)
            .unwrap();
    }

    #[test]
    fn receives_eyetrackvr_native_osc_and_combines_eye_directions() {
        let (mut receiver, sender, addr) = make_receiver_and_sender(true);
        send_vrc_native_packet(&sender, addr, [0.5, 0.0, 1.0, 0.0, 0.5, 1.0]);
        wait_for_packet(&receiver.socket);
        let before_receive = Instant::now();
        let EyeGazeUpdate::Sample {
            orientation,
            expires_at,
        } = receiver.receive(Duration::from_millis(10)).unwrap()
        else {
            panic!("expected EyeTrackVR gaze sample");
        };
        let expected = Vec3::new(0.25, 0.25, -1.0).normalize();
        assert!((orientation * Vec3::NEG_Z).abs_diff_eq(expected, 1e-6));
        assert!(expires_at >= before_receive + MAX_SAMPLE_AGE);

        send_vrc_native_packet(&sender, addr, [0.0, 0.0, 1.0, f32::NAN, 0.0, 1.0]);
        wait_for_packet(&receiver.socket);
        assert_eq!(
            receiver.receive(Duration::from_millis(20)).unwrap(),
            EyeGazeUpdate::NoSample
        );
    }

    #[test]
    fn disabling_vrc_native_still_accepts_alvr_gaze() {
        let (mut receiver, sender, addr) = make_receiver_and_sender(false);
        send_vrc_native_packet(&sender, addr, [0.5, 0.0, 1.0, 0.5, 0.0, 1.0]);
        wait_for_packet(&receiver.socket);
        assert_eq!(
            receiver.receive(Duration::from_millis(10)).unwrap(),
            EyeGazeUpdate::NoSample
        );

        let expected = Quat::from_rotation_x(0.2);
        send_gaze_packet(&sender, addr, 1, 1, 0, expected.to_array());
        wait_for_packet(&receiver.socket);
        let received = receiver
            .receive(Duration::from_millis(20))
            .unwrap()
            .orientation()
            .expect("ALVR gaze is still accepted");
        assert!(received.abs_diff_eq(expected, 1e-6));
    }

    #[test]
    fn rejects_invalid_and_stale_packets() {
        let (mut receiver, sender, addr) = make_receiver_and_sender(true);

        // Wrong OSC address
        let wrong_addr = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: "/alvr/eye/other".into(),
            args: vec![
                OscType::Int(1),
                OscType::Int(1),
                OscType::Int(0),
                OscType::Float(0.0),
                OscType::Float(0.0),
                OscType::Float(0.0),
                OscType::Float(1.0),
            ],
        }))
        .unwrap();
        sender.send_to(&wrong_addr, addr).unwrap();

        // OSC bundle (rejected before decode)
        let bundle = rosc::encoder::encode(&OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![],
        }))
        .unwrap();
        sender.send_to(&bundle, addr).unwrap();

        // Oversized datagram
        sender
            .send_to(&[b'/'; MAX_DATAGRAM_SIZE + 8], addr)
            .unwrap();

        // Invalid `valid` flag, negative age, stale age (> 100ms)
        send_gaze_packet(&sender, addr, 2, 2, 0, [0.0, 0.0, 0.0, 1.0]);
        send_gaze_packet(&sender, addr, 3, 1, -1, [0.0, 0.0, 0.0, 1.0]);
        send_gaze_packet(&sender, addr, 4, 1, 100_001, [0.0, 0.0, 0.0, 1.0]);

        // Zero, NaN, and backward-facing (180 deg Y rotation) quaternions
        send_gaze_packet(&sender, addr, 5, 1, 0, [0.0, 0.0, 0.0, 0.0]);
        send_gaze_packet(&sender, addr, 6, 1, 0, [f32::NAN, 0.0, 0.0, 1.0]);
        send_gaze_packet(
            &sender,
            addr,
            7,
            1,
            0,
            Quat::from_rotation_y(std::f32::consts::PI).to_array(),
        );
        wait_for_packet(&receiver.socket);
        std::thread::sleep(Duration::from_millis(5));

        assert_eq!(
            receiver.receive(Duration::from_millis(10)).unwrap(),
            EyeGazeUpdate::NoSample
        );

        // None of the rejected packets should have advanced `last_packet`, so sequence 1 is valid.
        let sentinel = Quat::from_rotation_y(-0.15);
        send_gaze_packet(&sender, addr, 1, 1, 0, sentinel.to_array());
        wait_for_packet(&receiver.socket);
        assert!(
            receiver
                .receive(Duration::from_millis(20))
                .unwrap()
                .orientation()
                .expect("expected sentinel gaze after invalid packets")
                .abs_diff_eq(sentinel, 1e-5)
        );
    }

    #[test]
    fn sequence_ordering_wrapping_and_valid_zero() {
        let (mut receiver, sender, addr) = make_receiver_and_sender(true);
        let q1 = Quat::from_rotation_x(0.1);
        let q2 = Quat::from_rotation_x(-0.2);

        // Start near u32::MAX (-1 as i32)
        send_gaze_packet(&sender, addr, -1, 1, 0, q1.to_array());
        wait_for_packet(&receiver.socket);
        assert!(
            receiver
                .receive(Duration::from_millis(10))
                .unwrap()
                .orientation()
                .unwrap()
                .abs_diff_eq(q1, 1e-5)
        );

        // Non-increasing tracking timestamp is ignored without consuming queued packets
        send_gaze_packet(&sender, addr, 0, 1, 0, q2.to_array());
        wait_for_packet(&receiver.socket);
        assert_eq!(
            receiver.receive(Duration::from_millis(10)).unwrap(),
            EyeGazeUpdate::NoSample
        );

        // Wrapping u32::MAX -> 0 is accepted on advancing tracking timestamp
        assert!(
            receiver
                .receive(Duration::from_millis(20))
                .unwrap()
                .orientation()
                .unwrap()
                .abs_diff_eq(q2, 1e-5)
        );

        // Duplicate and older sequence numbers are rejected
        send_gaze_packet(&sender, addr, 0, 1, 0, q1.to_array());
        send_gaze_packet(&sender, addr, -1, 1, 0, q1.to_array());
        wait_for_packet(&receiver.socket);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            receiver.receive(Duration::from_millis(30)).unwrap(),
            EyeGazeUpdate::NoSample
        );

        // An explicit loss takes precedence over an earlier valid sample in the same poll.
        send_gaze_packet(&sender, addr, 1, 1, 0, q1.to_array());
        send_gaze_packet(&sender, addr, 2, 0, 0, [0.0, 0.0, 0.0, 0.0]);
        wait_for_packet(&receiver.socket);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            receiver.receive(Duration::from_millis(40)).unwrap(),
            EyeGazeUpdate::Invalid
        );

        // Sequence 1 is now stale after sequence 2 (valid == 0) was accepted.
        send_gaze_packet(&sender, addr, 1, 1, 0, q1.to_array());
        wait_for_packet(&receiver.socket);
        assert_eq!(
            receiver.receive(Duration::from_millis(50)).unwrap(),
            EyeGazeUpdate::NoSample
        );
    }
}
