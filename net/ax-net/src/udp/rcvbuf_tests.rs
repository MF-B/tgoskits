use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult},
    phy::{ChecksumCapabilities, Device, Loopback, Medium, TxToken},
    time::Instant,
    wire::{HardwareAddress, IpCidr, Ipv4Address, Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr},
};

use super::*;

const LOOPBACK: Ipv4Address = Ipv4Address::new(127, 0, 0, 1);
const SENDER_PORT: u16 = 32300;
const PAYLOAD_LEN: usize = 1000;
const BATCH: u32 = 400;

struct Loop {
    device: Loopback,
    interface: Interface,
}

impl Loop {
    fn new() -> Self {
        let mut device = Loopback::new(Medium::Ip);
        let mut interface = Interface::new(
            Config::new(HardwareAddress::Ip),
            &mut device,
            Instant::from_millis(0),
        );
        interface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(LOOPBACK.into(), 8)).unwrap());
        Self { device, interface }
    }

    /// Delivers one numbered datagram per sequence number to `port`.
    /// Datagrams enter the device directly, so smoltcp TX state shared
    /// with concurrently running tests never carries them.
    fn deliver_batch(&mut self, port: u16) {
        for seq in 0..BATCH {
            let payload = numbered_payload(seq);
            let udp = UdpRepr {
                src_port: SENDER_PORT,
                dst_port: port,
            };
            let ip = Ipv4Repr {
                src_addr: LOOPBACK,
                dst_addr: LOOPBACK,
                next_header: IpProtocol::Udp,
                payload_len: udp.header_len() + payload.len(),
                hop_limit: 64,
            };
            let checksum = ChecksumCapabilities::default();
            let token = self.device.transmit(Instant::from_millis(0)).unwrap();
            token.consume(ip.buffer_len() + ip.payload_len, |buffer| {
                let mut packet = Ipv4Packet::new_unchecked(buffer);
                ip.emit(&mut packet, &checksum);
                udp.emit(
                    &mut UdpPacket::new_unchecked(packet.payload_mut()),
                    &LOOPBACK.into(),
                    &LOOPBACK.into(),
                    payload.len(),
                    |data| data.copy_from_slice(&payload),
                    &checksum,
                );
            });
            let mut sockets = SOCKET_SET.inner.lock();
            let result = self.interface.poll_ingress_single(
                Instant::from_millis(0),
                &mut self.device,
                &mut sockets,
            );
            assert_ne!(result, PollIngressSingleResult::None);
        }
    }
}

fn numbered_payload(seq: u32) -> Vec<u8> {
    let mut payload = vec![seq as u8; PAYLOAD_LEN];
    payload[..4].copy_from_slice(&seq.to_le_bytes());
    payload
}

fn bound_socket(port: u16) -> UdpSocket {
    let socket = UdpSocket::new();
    socket.with_smol_socket(|socket| socket.bind((LOOPBACK, port)).unwrap());
    socket
}

fn set_rcvbuf(socket: &UdpSocket, requested: usize) {
    socket
        .set_option(SetSocketOption::ReceiveBuffer(&requested))
        .unwrap();
}

fn get_rcvbuf(socket: &UdpSocket) -> usize {
    let mut size = 0;
    socket
        .get_option(GetSocketOption::ReceiveBuffer(&mut size))
        .unwrap();
    size
}

/// Reads until the queue is empty and returns the sequence numbers and
/// total payload bytes read, checking that every datagram is intact.
fn drain(socket: &UdpSocket) -> (Vec<u32>, usize) {
    let mut sequences = Vec::new();
    let mut bytes = 0;
    let mut buffer = [0; PAYLOAD_LEN + 1];
    loop {
        match socket.try_recv(&mut buffer[..], &mut RecvOptions::default()) {
            Ok(len) => {
                let seq = u32::from_le_bytes(buffer[..4].try_into().unwrap());
                assert_eq!(buffer[..len], numbered_payload(seq)[..]);
                sequences.push(seq);
                bytes += len;
            }
            Err(NetError::WouldBlock) => return (sequences, bytes),
            Err(err) => panic!("unexpected UDP receive error: {err:?}"),
        }
    }
}

#[test]
fn rcvbuf_per_socket() {
    let mut net = Loop::new();
    let small = bound_socket(32301);
    let large = bound_socket(32302);
    set_rcvbuf(&small, 8 * 1024);
    set_rcvbuf(&large, 128 * 1024);
    assert_eq!(get_rcvbuf(&small), 16 * 1024);
    assert_eq!(get_rcvbuf(&large), 256 * 1024);
    set_rcvbuf(&large, 64 * 1024);
    assert_eq!(get_rcvbuf(&small), 16 * 1024);
    assert_eq!(get_rcvbuf(&large), 128 * 1024);
    set_rcvbuf(&large, 128 * 1024);

    net.deliver_batch(32301);
    net.deliver_batch(32302);

    // Payload accounting admits whole datagrams up to the effective size.
    assert_eq!(drain(&small), ((0..16).collect(), 16_000));
    let (large_seqs, large_bytes) = drain(&large);
    assert_eq!(large_seqs, (0..262).collect::<Vec<_>>());
    assert_eq!(large_bytes, 262_000);
    assert!(large_bytes > UDP_RX_BUF_LEN);
}

#[test]
fn rcvbuf_shrink_keeps_queued() {
    let mut net = Loop::new();
    let socket = bound_socket(32303);
    set_rcvbuf(&socket, 128 * 1024);
    net.deliver_batch(32303);
    assert!(socket.with_smol_socket(|socket| socket.recv_queue()) > 16 * 1024);

    set_rcvbuf(&socket, 8 * 1024);
    assert_eq!(get_rcvbuf(&socket), 16 * 1024);
    // The queue (262 KB) exceeds the new size, so arrivals are dropped
    // until it drains instead of being appended behind older datagrams.
    net.deliver_batch(32303);
    assert_eq!(drain(&socket), ((0..262).collect(), 262_000));

    net.deliver_batch(32303);
    assert_eq!(drain(&socket), ((0..16).collect(), 16_000));
}
