use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, SocketSet},
    phy::{Loopback, Medium},
    time::Instant,
    wire::{HardwareAddress, IpCidr, Ipv4Address},
};

use super::*;

const SMALL: usize = 8 * 1024;
const LARGE: usize = 128 * 1024;
const DATAGRAMS: u32 = 400;
const DATAGRAM_LEN: usize = 1000;

struct InMemoryUdp {
    device: Loopback,
    interface: Interface,
    senders: SocketSet<'static>,
    sender: SocketHandle,
    source: IpEndpoint,
}

impl InMemoryUdp {
    fn new() -> Self {
        let address = Ipv4Address::new(127, 0, 0, 7);
        let mut device = Loopback::new(Medium::Ip);
        let mut interface =
            Interface::new(Config::new(HardwareAddress::Ip), &mut device, Instant::ZERO);
        interface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(address.into(), 8)).unwrap());

        let mut senders = SocketSet::new(vec![]);
        let source = IpEndpoint::new(address.into(), 49200);
        let mut socket = smol::Socket::new(
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; DATAGRAM_LEN]),
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; DATAGRAM_LEN]),
        );
        socket.bind(source).unwrap();
        let sender = senders.add(socket);
        Self {
            device,
            interface,
            senders,
            sender,
            source,
        }
    }

    fn receiver(&self, port: u16) -> UdpSocket {
        let receiver = UdpSocket::new();
        // Bind only the transport endpoint: the test provides its own IP
        // interface and does not start the global network service.
        receiver.with_smol_socket(|socket| socket.bind((self.source.addr, port)).unwrap());
        receiver
    }

    fn send(&mut self, sequence: u32, ports: &[u16]) {
        let packet = datagram(sequence);
        for &port in ports {
            let target = IpEndpoint::new(self.source.addr, port);
            self.senders
                .get_mut::<smol::Socket>(self.sender)
                .send_slice(&packet, target)
                .unwrap();
            self.interface
                .poll_egress(Instant::ZERO, &mut self.device, &mut self.senders);
            let ingress = self.interface.poll_ingress_single(
                Instant::ZERO,
                &mut self.device,
                &mut SOCKET_SET.inner.lock(),
            );
            assert_ne!(ingress, PollIngressSingleResult::None);
        }
    }

    fn send_batch(&mut self, ports: &[u16]) {
        for sequence in 0..DATAGRAMS {
            self.send(sequence, ports);
        }
    }

    fn receive(&self, receiver: &UdpSocket) -> Option<u32> {
        let mut packet = [0; DATAGRAM_LEN + 1];
        let mut from = SocketAddrEx::Ip("0.0.0.0:0".parse().unwrap());
        let mut options = RecvOptions {
            from: Some(&mut from),
            flags: RecvFlags::DONTWAIT,
            ..RecvOptions::default()
        };
        match receiver.try_recv(&mut packet[..], &mut options) {
            Ok(len) => {
                assert_eq!(len, DATAGRAM_LEN);
                assert_eq!(from.into_ip().unwrap(), SocketAddr::from(self.source));
                let sequence = u32::from_be_bytes(packet[..4].try_into().unwrap());
                assert_eq!(packet[..len], datagram(sequence), "sequence {sequence}");
                Some(sequence)
            }
            Err(NetError::WouldBlock) => None,
            Err(error) => panic!("UDP receive failed: {error}"),
        }
    }

    fn drain(&self, receiver: &UdpSocket) -> Vec<u32> {
        core::iter::from_fn(|| self.receive(receiver)).collect()
    }
}

fn datagram(sequence: u32) -> [u8; DATAGRAM_LEN] {
    let mut packet = [sequence as u8; DATAGRAM_LEN];
    packet[..4].copy_from_slice(&sequence.to_be_bytes());
    packet
}

fn set_capacity(socket: &UdpSocket, requested: usize) -> usize {
    socket
        .set_option(SetSocketOption::ReceiveBuffer(&requested))
        .unwrap();
    capacity(socket)
}

fn capacity(socket: &UdpSocket) -> usize {
    let mut effective = 0;
    socket
        .get_option(GetSocketOption::ReceiveBuffer(&mut effective))
        .unwrap();
    effective
}

fn record(phase: &str, request: usize, readback: usize, datagrams: &[u32]) {
    let count = datagrams.len();
    std::println!(
        "{phase} request={request} readback={readback} packets={count} payload_bytes={}",
        count * DATAGRAM_LEN,
    );
}

#[test]
fn limits_apply_before_bind_and_stay_local() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let a = UdpSocket::new();
    let b = UdpSocket::new();
    assert_eq!(capacity(&a), UDP_RX_BUF_LEN);
    assert_eq!(set_capacity(&a, SMALL), 2 * SMALL);
    assert_eq!(set_capacity(&b, LARGE), 2 * LARGE);
    assert_eq!(set_capacity(&a, 0), 2304);
    assert_eq!(set_capacity(&a, usize::MAX), 2 * SO_RCVBUF_REQUEST_MAX);
    assert_eq!(capacity(&b), 2 * LARGE);
    b.with_smol_socket(|s| s.bind(49205).unwrap());
    assert_eq!(capacity(&b), 2 * LARGE);
}

#[test]
fn rcvbuf_per_socket() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = InMemoryUdp::new();
    let small = link.receiver(49201);
    let large = link.receiver(49202);
    let low = set_capacity(&small, SMALL);
    let high = set_capacity(&large, LARGE);
    let changed = set_capacity(&large, LARGE / 2);
    let unchanged = capacity(&small);
    set_capacity(&large, LARGE);

    link.send_batch(&[49201, 49202]);
    let small_packets = link.drain(&small);
    let large_packets = link.drain(&large);
    record("delayed-small", SMALL, low, &small_packets);
    record("delayed-large", LARGE, high, &large_packets);

    assert_eq!((low, high), (2 * SMALL, 2 * LARGE));
    assert_eq!((unchanged, changed), (low, LARGE));
    assert_eq!(small_packets, (0..16).collect::<Vec<_>>());
    assert_eq!(large_packets, (0..262).collect::<Vec<_>>());
    assert!(large_packets.len() * DATAGRAM_LEN > UDP_RX_BUF_LEN);
}

#[test]
fn rcvbuf_shrink_keeps_queued() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = InMemoryUdp::new();
    let socket = link.receiver(49204);
    set_capacity(&socket, LARGE);
    link.send_batch(&[49204]);
    assert!(socket.with_smol_socket(|s| s.recv_queue()) > 2 * SMALL);
    let shrunk = set_capacity(&socket, SMALL);
    link.send(DATAGRAMS, &[49204]);
    let retained = link.drain(&socket);
    record("shrink-retained", SMALL, shrunk, &retained);
    let physical = socket.with_smol_socket(|s| s.payload_recv_capacity());
    link.send_batch(&[49204]);
    let refilled = link.drain(&socket);
    record("shrink-refill", SMALL, capacity(&socket), &refilled);

    assert_eq!(shrunk, 2 * SMALL);
    assert_eq!(retained, (0..262).collect::<Vec<_>>());
    assert_eq!(physical, shrunk);
    assert_eq!(refilled, (0..16).collect::<Vec<_>>());
}

#[test]
fn first_shrink_preserves_the_default_queue() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = InMemoryUdp::new();
    let socket = link.receiver(49206);
    link.send_batch(&[49206]);
    assert_eq!(capacity(&socket), UDP_RX_BUF_LEN);
    assert_eq!(set_capacity(&socket, SMALL), 2 * SMALL);
    assert!(socket.poll().contains(IoEvents::IN));

    let mut from = SocketAddrEx::Ip("0.0.0.0:0".parse().unwrap());
    let mut truncated = false;
    let mut prefix = [0xff; 8];
    let mut options = RecvOptions {
        from: Some(&mut from),
        flags: RecvFlags::PEEK | RecvFlags::TRUNCATE,
        truncated: Some(&mut truncated),
        ..RecvOptions::default()
    };
    assert_eq!(
        socket.try_recv(&mut prefix[..], &mut options),
        Ok(DATAGRAM_LEN)
    );
    assert!(truncated);
    assert_eq!(prefix, datagram(0)[..prefix.len()]);
    assert_eq!(from.into_ip().unwrap(), SocketAddr::from(link.source));
    assert_eq!(link.drain(&socket), (0..65).collect::<Vec<_>>());
    assert!(!socket.poll().contains(IoEvents::IN));
    link.send_batch(&[49206]);
    assert_eq!(link.drain(&socket), (0..16).collect::<Vec<_>>());
}

#[test]
fn admission_resumes_before_the_queue_is_empty() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    const PORT: u16 = 49207;
    let mut link = InMemoryUdp::new();
    let socket = link.receiver(PORT);
    set_capacity(&socket, LARGE);
    for seq in 0..40 {
        link.send(seq, &[PORT]);
    }
    set_capacity(&socket, SMALL);
    // There is still physical space. Only the new limit can reject this probe.
    link.send(99, &[PORT]);
    for seq in 0..36 {
        assert_eq!(link.receive(&socket), Some(seq));
    }
    for seq in 100..120 {
        link.send(seq, &[PORT]);
    }
    // Four old packets and exactly twelve new ones fit the small budget.
    let expected = (36..40).chain(100..112).collect::<Vec<_>>();
    assert_eq!(link.drain(&socket), expected);
}

#[test]
fn growth_preserves_a_wrapped_queue() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    const PORT: u16 = 49203;
    let mut link = InMemoryUdp::new();
    let receiver = link.receiver(PORT);
    assert_eq!(set_capacity(&receiver, SMALL), 2 * SMALL);
    for sequence in 0..12 {
        link.send(sequence, &[PORT]);
    }
    for sequence in 0..8 {
        assert_eq!(link.receive(&receiver), Some(sequence));
    }
    // Write over the end of the 16-packet ring with live data in both
    // segments, then grow it and fill past the old capacity.
    for sequence in 12..20 {
        link.send(sequence, &[PORT]);
    }
    assert_eq!(set_capacity(&receiver, LARGE), 2 * LARGE);
    for sequence in 20..32 {
        link.send(sequence, &[PORT]);
    }
    assert_eq!(link.drain(&receiver), (8..32).collect::<Vec<_>>());
}
