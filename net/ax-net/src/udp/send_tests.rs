//! Host tests for UDP send staging and loopback delivery semantics.
//!
//! These tests exercise the public `try_send` path with real smoltcp sockets in
//! the crate-wide socket set. The global network service is intentionally left
//! uninitialized, so explicit loopback bindings are installed directly in the
//! socket set and (where the smoltcp path is under test) a private smoltcp
//! interface is polled by `LoopbackLink`. Tests take `HOST_SOCKET_TEST_LOCK`
//! so no other test-owned interface can consume a queued datagram.

use alloc::{boxed::Box, sync::Arc, task::Wake};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    task::Waker,
};
use std::sync::Mutex as StdMutex;

use ax_io::{IoError, IoResult};
use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, PollResult},
    phy::{Loopback, Medium},
    time::Instant,
    wire::{HardwareAddress, IpCidr, Ipv4Address},
};

use super::*;

const LOOPBACK: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

fn smol_addr() -> IpAddress {
    IpAddress::Ipv4(LOOPBACK)
}

fn bind_smol_loopback(socket: &UdpSocket, port: u16) {
    socket.with_smol_socket(|smol_socket| {
        smol_socket.bind((smol_addr(), port)).unwrap();
    });
    *socket.local_addr.lock() = Some(IpEndpoint::new(smol_addr(), port));
}

fn bind_sender(port: u16) -> UdpSocket {
    let socket = UdpSocket::new();
    bind_smol_loopback(&socket, port);
    socket
}

fn bind_receiver(port: u16, reuse_port: bool) -> UdpSocket {
    let socket = UdpSocket::new();
    bind_smol_loopback(&socket, port);
    SOCKET_SET
        .udp_bind(socket.handle, smol_addr(), port, reuse_port, false)
        .unwrap();
    socket
}

/// A receiver that is only reachable through the direct loopback enqueue. It
/// deliberately leaves the smoltcp socket unbound so a test cannot pass by
/// silently falling back to the normal interface path.
fn bind_fastpath_receiver(port: u16) -> UdpSocket {
    let socket = UdpSocket::new();
    SOCKET_SET
        .udp_bind(socket.handle, smol_addr(), port, false, false)
        .unwrap();
    socket
}

/// Makes the port lookup ambiguous so `try_send` takes the normal smoltcp
/// path. Only `receiver` is bound in smoltcp, so a correctly working normal
/// path still delivers to it.
fn bind_ambiguous_receiver(port: u16) -> (UdpSocket, UdpSocket) {
    let receiver = bind_receiver(port, true);
    let shadow = UdpSocket::new();
    SOCKET_SET
        .udp_bind(shadow.handle, smol_addr(), port, true, false)
        .unwrap();
    (receiver, shadow)
}

fn send_options(port: u16) -> SendOptions {
    SendOptions {
        to: Some(SocketAddrEx::Ip(SocketAddr::new(
            IpAddr::V4(LOOPBACK),
            port,
        ))),
        ..SendOptions::default()
    }
}

fn recv_one(socket: &UdpSocket) -> Option<(Vec<u8>, SocketAddr)> {
    let mut buf = [0u8; 1024];
    let mut from = SocketAddrEx::Ip("0.0.0.0:0".parse().unwrap());
    let mut options = RecvOptions {
        from: Some(&mut from),
        flags: RecvFlags::DONTWAIT,
        ..RecvOptions::default()
    };
    match socket.try_recv(&mut buf[..], &mut options) {
        Ok(len) => Some((buf[..len].to_vec(), from.into_ip().unwrap())),
        Err(NetError::WouldBlock) => None,
        Err(error) => panic!("UDP receive failed: {error}"),
    }
}

fn recv_with_cmsg(socket: &UdpSocket) -> (Vec<u8>, Vec<IpCmsg>) {
    let mut buf = [0u8; 64];
    let mut cmsg = Vec::new();
    let mut from = SocketAddrEx::Ip("0.0.0.0:0".parse().unwrap());
    let mut options = RecvOptions {
        from: Some(&mut from),
        flags: RecvFlags::DONTWAIT,
        cmsg: Some(&mut cmsg),
        ..RecvOptions::default()
    };
    let len = socket.try_recv(&mut buf[..], &mut options).unwrap();
    let cmsgs = cmsg
        .into_iter()
        .filter_map(|data| data.into_any().downcast::<IpCmsg>().ok().map(|data| *data))
        .collect();
    (buf[..len].to_vec(), cmsgs)
}

fn sender_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(LOOPBACK), port)
}

fn watch_receiver(receiver: &UdpSocket) -> Arc<CountingWaker> {
    let waker = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let task_waker = Waker::from(waker.clone());
    receiver.with_smol_socket(|socket| socket.register_recv_waker(&task_waker));
    waker
}

struct CountingWaker(AtomicUsize);

impl CountingWaker {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Counts `request_poll` calls made on this thread while the guard is alive.
struct PollRequestCounter(Arc<AtomicUsize>);

impl PollRequestCounter {
    fn install() -> Self {
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        crate::POLL_REQUEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                observed.fetch_add(1, Ordering::SeqCst);
            }));
        });
        Self(count)
    }

    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Drop for PollRequestCounter {
    fn drop(&mut self) {
        crate::POLL_REQUEST_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

/// A source that claims `total` bytes but can only supply `data` before
/// returning the configured error (or EOF when `error` is `None`).
struct ScriptedReader {
    data: &'static [u8],
    total: usize,
    error: Option<IoError>,
    pos: usize,
}

impl ScriptedReader {
    fn failing(total: usize, data: &'static [u8], error: IoError) -> Self {
        Self {
            data,
            total,
            error: Some(error),
            pos: 0,
        }
    }

    fn short(total: usize, data: &'static [u8]) -> Self {
        Self {
            data,
            total,
            error: None,
            pos: 0,
        }
    }
}

impl Read for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if self.pos < self.data.len() {
            let n = (self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        match self.error {
            Some(error) => Err(error),
            None => Ok(0),
        }
    }
}

impl IoBuf for ScriptedReader {
    fn remaining(&self) -> usize {
        self.total
    }
}

struct LoopbackLink {
    device: Loopback,
    interface: Interface,
}

impl LoopbackLink {
    fn new() -> Self {
        let mut device = Loopback::new(Medium::Ip);
        let mut interface =
            Interface::new(Config::new(HardwareAddress::Ip), &mut device, Instant::ZERO);
        interface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(Ipv4Address::new(127, 0, 0, 1).into(), 8))
                .unwrap()
        });
        Self { device, interface }
    }

    /// Runs protocol work on the private interface until it is idle. Returns
    /// whether any socket or device state changed.
    fn poll(&mut self) -> bool {
        let mut sockets = SOCKET_SET.inner.lock();
        let mut progressed = false;
        for _ in 0..256 {
            let ingress =
                self.interface
                    .poll_ingress_single(Instant::ZERO, &mut self.device, &mut sockets);
            let egress = self
                .interface
                .poll_egress(Instant::ZERO, &mut self.device, &mut sockets);
            if ingress == PollIngressSingleResult::None && egress == PollResult::None {
                return progressed;
            }
            progressed = true;
        }
        panic!("loopback interface did not become idle");
    }
}

#[test]
fn loopback_read_error_commits_nothing_and_preserves_error() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let receiver = bind_fastpath_receiver(48202);
    let waker = watch_receiver(&receiver);
    let sender = bind_sender(48201);
    let mut options = send_options(48202);

    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::failing(8, b"ab", IoError::BadAddress);
    assert_eq!(
        sender.try_send(&mut reader, &mut options),
        Err(NetError::Io(IoError::BadAddress))
    );
    assert_eq!(polls.count(), 0, "a failed read must not request a poll");
    drop(polls);

    assert_eq!(waker.count(), 0);
    assert_eq!(recv_one(&receiver), None);
    assert!(!receiver.poll().contains(IoEvents::IN));
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert!(sender.cork.lock().is_none());

    // A later complete read still reaches the fast-path receiver.
    assert_eq!(sender.try_send(&b"ok"[..], &mut options), Ok(2));
    assert_eq!(
        recv_one(&receiver),
        Some((b"ok".to_vec(), sender_addr(48201)))
    );
    assert_eq!(waker.count(), 1);
}

#[test]
fn loopback_short_read_commits_nothing() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let receiver = bind_fastpath_receiver(48222);
    let waker = watch_receiver(&receiver);
    let sender = bind_sender(48221);
    let mut options = send_options(48222);

    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::short(8, b"ab");
    assert_eq!(
        sender.try_send(&mut reader, &mut options),
        Err(NetError::Io(IoError::UnexpectedEof))
    );
    assert_eq!(polls.count(), 0);
    drop(polls);

    assert_eq!(waker.count(), 0);
    assert_eq!(recv_one(&receiver), None);
    assert!(!receiver.poll().contains(IoEvents::IN));
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert!(sender.cork.lock().is_none());
}

#[test]
fn normal_path_read_error_commits_nothing_and_preserves_error() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = LoopbackLink::new();
    let (receiver, _shadow) = bind_ambiguous_receiver(48212);
    let waker = watch_receiver(&receiver);
    let sender = bind_sender(48211);
    let mut options = send_options(48212);
    let capacity = sender.with_smol_socket(|socket| socket.payload_send_capacity());

    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::failing(8, b"ab", IoError::BadAddress);
    assert_eq!(
        sender.try_send(&mut reader, &mut options),
        Err(NetError::Io(IoError::BadAddress))
    );
    assert_eq!(polls.count(), 0, "a failed read must not request a poll");
    drop(polls);

    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert_eq!(
        sender.with_smol_socket(|socket| socket.payload_send_capacity()),
        capacity
    );
    assert!(sender.cork.lock().is_none());
    assert!(!link.poll(), "a failed read must not queue egress data");
    assert_eq!(waker.count(), 0);
    assert_eq!(recv_one(&receiver), None);

    // The ambiguous binding keeps the normal smoltcp path in use; a healthy
    // datagram must still cross the private loopback interface.
    assert_eq!(sender.try_send(&b"ok"[..], &mut options), Ok(2));
    assert!(link.poll());
    assert_eq!(
        recv_one(&receiver),
        Some((b"ok".to_vec(), sender_addr(48211)))
    );
    assert!(waker.count() >= 1);
}

#[test]
fn normal_path_short_read_commits_nothing() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = LoopbackLink::new();
    let (receiver, _shadow) = bind_ambiguous_receiver(48232);
    let waker = watch_receiver(&receiver);
    let sender = bind_sender(48231);
    let mut options = send_options(48232);
    let capacity = sender.with_smol_socket(|socket| socket.payload_send_capacity());

    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::short(8, b"ab");
    assert_eq!(
        sender.try_send(&mut reader, &mut options),
        Err(NetError::Io(IoError::UnexpectedEof))
    );
    assert_eq!(polls.count(), 0);
    drop(polls);

    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert_eq!(
        sender.with_smol_socket(|socket| socket.payload_send_capacity()),
        capacity
    );
    assert!(sender.cork.lock().is_none());
    assert!(!link.poll(), "a short read must not queue egress data");
    assert_eq!(waker.count(), 0);
    assert_eq!(recv_one(&receiver), None);
}

#[test]
fn msg_more_read_error_leaves_pending_cork_untouched() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let sender = bind_sender(48241);
    let mut more = SendOptions {
        to: Some(SocketAddrEx::Ip(SocketAddr::new(
            IpAddr::V4(LOOPBACK),
            48242,
        ))),
        flags: SendFlags::MORE,
        ..SendOptions::default()
    };

    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::failing(8, b"ab", IoError::BadAddress);
    assert_eq!(
        sender.try_send(&mut reader, &mut more),
        Err(NetError::Io(IoError::BadAddress))
    );
    assert_eq!(polls.count(), 0, "a failed read must not request a poll");
    drop(polls);

    assert!(sender.cork.lock().is_none());
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);

    // A short first read also leaves no partial cork behind.
    let mut reader = ScriptedReader::short(8, b"ab");
    assert_eq!(
        sender.try_send(&mut reader, &mut more),
        Err(NetError::Io(IoError::UnexpectedEof))
    );
    assert!(sender.cork.lock().is_none());

    // Accumulate a datagram, then fail while appending to it.
    assert_eq!(sender.try_send(&b"abc"[..], &mut more), Ok(3));
    assert_eq!(
        sender.cork.lock().as_ref().unwrap().buf.as_slice(),
        &b"abc"[..]
    );

    let mut reader = ScriptedReader::failing(6, b"xy", IoError::ResourceBusy);
    assert_eq!(
        sender.try_send(&mut reader, &mut more),
        Err(NetError::Io(IoError::ResourceBusy))
    );
    assert_eq!(
        sender.cork.lock().as_ref().unwrap().buf.as_slice(),
        &b"abc"[..]
    );

    let mut reader = ScriptedReader::short(6, b"xy");
    assert_eq!(
        sender.try_send(&mut reader, &mut more),
        Err(NetError::Io(IoError::UnexpectedEof))
    );
    assert_eq!(
        sender.cork.lock().as_ref().unwrap().buf.as_slice(),
        &b"abc"[..]
    );

    // A successful flush consumes the current buffer, clears the cork and
    // commits exactly the concatenated payload.
    let mut flush = SendOptions {
        to: Some(SocketAddrEx::Ip(SocketAddr::new(
            IpAddr::V4(LOOPBACK),
            48242,
        ))),
        ..SendOptions::default()
    };
    assert_eq!(sender.try_send(&b"de"[..], &mut flush), Ok(2));
    assert!(sender.cork.lock().is_none());
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 5);
}

#[test]
fn cork_flush_read_error_keeps_pending_datagram() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let mut link = LoopbackLink::new();
    let receiver = bind_receiver(48252, false);
    let waker = watch_receiver(&receiver);
    let sender = bind_sender(48251);
    let mut more = SendOptions {
        to: Some(SocketAddrEx::Ip(SocketAddr::new(
            IpAddr::V4(LOOPBACK),
            48252,
        ))),
        flags: SendFlags::MORE,
        ..SendOptions::default()
    };

    assert_eq!(sender.try_send(&b"abc"[..], &mut more), Ok(3));
    assert!(!link.poll(), "MSG_MORE alone must not emit a datagram");
    assert_eq!(recv_one(&receiver), None);

    let mut flush = SendOptions {
        to: Some(SocketAddrEx::Ip(SocketAddr::new(
            IpAddr::V4(LOOPBACK),
            48252,
        ))),
        ..SendOptions::default()
    };
    let polls = PollRequestCounter::install();
    let mut reader = ScriptedReader::failing(4, b"x", IoError::BadAddress);
    assert_eq!(
        sender.try_send(&mut reader, &mut flush),
        Err(NetError::Io(IoError::BadAddress))
    );
    assert_eq!(polls.count(), 0, "a failed read must not request a poll");
    drop(polls);

    assert_eq!(
        sender.cork.lock().as_ref().unwrap().buf.as_slice(),
        &b"abc"[..]
    );
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert!(!link.poll(), "a failed flush must not queue egress data");
    assert_eq!(waker.count(), 0);
    assert_eq!(recv_one(&receiver), None);

    let mut reader = ScriptedReader::short(4, b"x");
    assert_eq!(
        sender.try_send(&mut reader, &mut flush),
        Err(NetError::Io(IoError::UnexpectedEof))
    );
    assert_eq!(
        sender.cork.lock().as_ref().unwrap().buf.as_slice(),
        &b"abc"[..]
    );
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);

    // Flush the still-pending datagram together with the current buffer.
    assert_eq!(sender.try_send(&b"de"[..], &mut flush), Ok(2));
    assert!(sender.cork.lock().is_none());
    assert!(link.poll());
    assert_eq!(
        recv_one(&receiver),
        Some((b"abcde".to_vec(), sender_addr(48251)))
    );
    assert_eq!(sender.with_smol_socket(|socket| socket.send_queue()), 0);
    assert!(waker.count() >= 1);
}

#[test]
fn loopback_fast_path_reports_zero_and_nonzero_tos() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();

    let zero_receiver = bind_fastpath_receiver(48272);
    zero_receiver
        .set_option(SetSocketOption::RecvTos(&true))
        .unwrap();
    let zero_sender = bind_sender(48271);
    assert_eq!(
        zero_sender.try_send(&b"zero"[..], &mut send_options(48272)),
        Ok(4)
    );
    let (payload, cmsg) = recv_with_cmsg(&zero_receiver);
    assert_eq!(payload, b"zero");
    assert_eq!(cmsg, [IpCmsg::Ipv4Tos(0)]);

    let tos_receiver = bind_fastpath_receiver(48282);
    tos_receiver
        .set_option(SetSocketOption::RecvTos(&true))
        .unwrap();
    let tos_sender = bind_sender(48281);
    tos_sender
        .set_option(SetSocketOption::IpTos(&0x2c))
        .unwrap();
    assert_eq!(
        tos_sender.try_send(&b"tos"[..], &mut send_options(48282)),
        Ok(3)
    );
    let (payload, cmsg) = recv_with_cmsg(&tos_receiver);
    assert_eq!(payload, b"tos");
    assert_eq!(cmsg, [IpCmsg::Ipv4Tos(0x2c)]);
}

#[test]
fn close_and_rebind_routes_to_the_current_binding() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let sender = bind_sender(48291);
    let first = bind_receiver(48292, false);

    assert_eq!(
        sender.try_send(&b"old"[..], &mut send_options(48292)),
        Ok(3)
    );
    assert_eq!(
        recv_one(&first),
        Some((b"old".to_vec(), sender_addr(48291)))
    );

    drop(first);
    let second = bind_receiver(48292, false);
    assert_eq!(
        sender.try_send(&b"new"[..], &mut send_options(48292)),
        Ok(3)
    );
    assert_eq!(
        recv_one(&second),
        Some((b"new".to_vec(), sender_addr(48291)))
    );
}

/// Rebinds the destination receiver while the caller's payload is being read.
/// Lookup and delivery must observe the current binding, not the handle that
/// existed when `try_send` started.
struct RebindOnRead {
    data: &'static [u8],
    total: usize,
    pos: usize,
    old: Option<UdpSocket>,
    port: u16,
    new: Arc<StdMutex<Option<UdpSocket>>>,
    rebound: bool,
}

impl Read for RebindOnRead {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if !self.rebound {
            self.rebound = true;
            self.old.take();
            let next = bind_receiver(self.port, false);
            *self.new.lock().unwrap() = Some(next);
        }
        let n = (self.data.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl IoBuf for RebindOnRead {
    fn remaining(&self) -> usize {
        self.total
    }
}

#[test]
fn rebind_during_read_delivers_to_the_current_binding() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();
    let old = bind_receiver(48392, false);
    let sender = bind_sender(48391);
    let rebound = Arc::new(StdMutex::new(None));
    let mut reader = RebindOnRead {
        data: b"move",
        total: 4,
        pos: 0,
        old: Some(old),
        port: 48392,
        new: Arc::clone(&rebound),
        rebound: false,
    };

    assert_eq!(
        sender.try_send(&mut reader, &mut send_options(48392)),
        Ok(4)
    );
    let new = rebound
        .lock()
        .unwrap()
        .take()
        .expect("the read must have closed and rebound the old receiver");
    assert_eq!(recv_one(&new), Some((b"move".to_vec(), sender_addr(48391))));
}

#[test]
fn zero_length_datagrams_are_preserved_on_both_paths() {
    let _guard = crate::HOST_SOCKET_TEST_LOCK.lock();

    // Direct loopback fast path.
    let fast_receiver = bind_fastpath_receiver(48402);
    let fast_waker = watch_receiver(&fast_receiver);
    let sender = bind_sender(48401);
    assert_eq!(sender.try_send(&b""[..], &mut send_options(48402)), Ok(0));
    assert_eq!(fast_waker.count(), 1);
    assert_eq!(
        recv_one(&fast_receiver),
        Some((Vec::new(), sender_addr(48401)))
    );

    // Normal smoltcp path (ambiguous binding forces the fallback).
    let mut link = LoopbackLink::new();
    let (receiver, _shadow) = bind_ambiguous_receiver(48412);
    let normal_sender = bind_sender(48411);
    assert_eq!(
        normal_sender.try_send(&b""[..], &mut send_options(48412)),
        Ok(0)
    );
    assert!(link.poll());
    assert_eq!(recv_one(&receiver), Some((Vec::new(), sender_addr(48411))));
}
