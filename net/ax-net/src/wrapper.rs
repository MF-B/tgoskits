//! Shared smoltcp socket-set wrapper.
//!
//! ax-net keeps one global smoltcp `SocketSet` behind this wrapper. The extra
//! UDP bind table fills the per-address bind semantics that smoltcp itself does
//! not track for all POSIX cases.
//!
//! # Ownership
//!
//! All TCP, UDP, and raw smoltcp socket handles live in the same handle space.
//! This is what allows the service poller, router snooping path, listen table,
//! and orphan reaper to coordinate without per-interface socket duplication.
//!
//! # UDP Side Table
//!
//! smoltcp validates whether a UDP socket can bind, but ax-net needs
//! Linux-style wildcard/specific-address conflict checks across sockets. The
//! `udp_binds` table records only successful public binds and is cleaned when a
//! socket is removed.
//!
//! # Lock Boundary
//!
//! The wrapper lock protects smoltcp socket state. Callers should keep the lock
//! scoped to direct socket access and avoid waking tasks or acquiring the outer
//! service lock while it is held. Loopback delivery holds `udp_binds` across the
//! socket-set lookup and the enqueue (`udp_binds -> inner`), and `remove`
//! follows the same order, so close/rebind cannot replace the receiver between
//! lookup and delivery.

use alloc::{vec, vec::Vec};

use ax_sync::Mutex;
use hashbrown::HashMap;
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::AnySocket,
    wire::IpAddress,
};

use crate::{NetError, NetResult, addr::listen_addrs_conflict};

/// One UDP bind ownership record. Overlapping UDP binds may share a port when
/// both owners request SO_REUSEADDR, or join an exact SO_REUSEPORT group.
#[derive(Clone, Debug)]
struct UdpBoundEntry {
    /// `None` represents a wildcard bind.
    addr: Option<IpAddress>,
    reuse_port: bool,
    reuse_address: bool,
    handle: SocketHandle,
}

/// Global socket container plus protocol-specific side tables.
pub(crate) struct SocketSetWrapper<'a> {
    /// The shared smoltcp socket set.
    pub inner: Mutex<SocketSet<'a>>,
    /// UDP bind ownership tracked with Linux-style wildcard/reuseport conflicts.
    udp_binds: Mutex<HashMap<u16, Vec<UdpBoundEntry>>>,
}

impl<'a> SocketSetWrapper<'a> {
    /// Creates an empty wrapper around smoltcp's socket set.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SocketSet::new(vec![])),
            udp_binds: Mutex::new(HashMap::new()),
        }
    }

    /// Adds a smoltcp socket and returns its global handle.
    pub fn add<T: AnySocket<'a>>(&self, socket: T) -> SocketHandle {
        let handle = self.inner.lock().add(socket);
        debug!("socket {}: created", handle);
        handle
    }

    /// Runs a closure with mutable access to one smoltcp socket.
    pub fn with_socket_mut<T: AnySocket<'a>, R, F>(&self, handle: SocketHandle, f: F) -> R
    where
        F: FnOnce(&mut T) -> R,
    {
        let mut set = self.inner.lock();
        let socket = set.get_mut(handle);
        f(socket)
    }

    /// Runs `f` with the uniquely bound IPv4 loopback UDP receiver.
    ///
    /// The bind table stays locked from lookup through the socket-set access
    /// and `f`, so a concurrent close/rebind cannot replace or invalidate the
    /// target after it was selected. Ambiguous reuse-port groups and
    /// missing/stale handles yield `None`; the caller then falls back to the
    /// normal router path.
    ///
    /// Lock order is `udp_binds -> inner`, matching [`remove`](Self::remove);
    /// callers must not hold `inner` when calling this method.
    pub fn with_unique_udp_loopback<T, R, F>(
        &self,
        dst_addr: IpAddress,
        dst_port: u16,
        f: F,
    ) -> Option<R>
    where
        T: AnySocket<'a>,
        F: FnOnce(&mut T) -> R,
    {
        let binds = self.udp_binds.lock();
        let entries = binds.get(&dst_port)?;
        let mut matching = entries
            .iter()
            .filter(|entry| entry.addr.is_none() || entry.addr == Some(dst_addr));
        let first = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        let handle = first.handle;
        let mut set = self.inner.lock();
        let socket = set.try_get_mut::<T>(handle)?;
        Some(f(socket))
    }

    /// Records a public UDP bind with Linux address and reuse conflict checks.
    pub fn udp_bind(
        &self,
        handle: SocketHandle,
        addr: IpAddress,
        port: u16,
        reuse_port: bool,
        reuse_address: bool,
    ) -> NetResult {
        if port == 0 {
            return Ok(());
        }
        let addr = (!addr.is_unspecified()).then_some(addr);
        let mut binds = self.udp_binds.lock();
        let entries = binds.entry(port).or_default();
        if entries.iter().any(|entry| {
            !(reuse_address && entry.reuse_address) && udp_binds_conflict(entry, addr, reuse_port)
        }) {
            return Err(NetError::AddrInUse);
        }
        entries.push(UdpBoundEntry {
            addr,
            reuse_port,
            reuse_address,
            handle,
        });
        Ok(())
    }

    /// Returns whether a UDP port can be used for an ephemeral bind.
    pub fn udp_port_available(&self, addr: IpAddress, port: u16) -> bool {
        if port == 0 {
            return true;
        }
        let addr = (!addr.is_unspecified()).then_some(addr);
        match self.udp_binds.lock().get(&port) {
            None => true,
            Some(entries) => !entries
                .iter()
                .any(|entry| listen_addrs_conflict(entry.addr, addr)),
        }
    }

    /// Removes a socket and all wrapper-maintained side-table state.
    pub fn remove(&self, handle: SocketHandle) {
        // Hold `udp_binds` until the handle is removed from `inner`, matching
        // the `udp_binds -> inner` order used by loopback delivery. A lookup
        // therefore never observes a half-removed binding or a stale handle.
        let mut binds = self.udp_binds.lock();
        binds.retain(|_, entries| {
            entries.retain(|entry| entry.handle != handle);
            !entries.is_empty()
        });
        self.inner.lock().remove(handle);
        debug!("socket {}: destroyed", handle);
    }
}

/// A new UDP bind conflicts with an existing owner unless both requested
/// SO_REUSEPORT on the exact same local address.
fn udp_binds_conflict(entry: &UdpBoundEntry, addr: Option<IpAddress>, reuse_port: bool) -> bool {
    listen_addrs_conflict(entry.addr, addr)
        && !(reuse_port && entry.reuse_port && entry.addr == addr)
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use std::{
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    use smoltcp::{
        iface::SocketSet,
        phy::PacketMeta,
        socket::udp,
        storage::PacketMetadata,
        wire::{IpAddress, IpEndpoint, Ipv4Address},
    };

    use super::*;

    fn addr(a: u8, b: u8, c: u8, d: u8) -> IpAddress {
        IpAddress::Ipv4(Ipv4Address::new(a, b, c, d))
    }

    fn entry(addr: Option<IpAddress>, reuse_port: bool) -> UdpBoundEntry {
        let mut sockets = SocketSet::new(vec![]);
        let handle = sockets.add(udp::Socket::new(
            udp::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; 8]),
            udp::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; 8]),
        ));
        UdpBoundEntry {
            handle,
            addr,
            reuse_port,
            reuse_address: false,
        }
    }

    #[test]
    fn wildcard_and_identical_udp_bindings_conflict() {
        let specific = Some(addr(192, 0, 2, 10));
        let owner = entry(specific, false);

        assert!(udp_binds_conflict(&owner, specific, false));
        assert!(udp_binds_conflict(&owner, None, false));
        assert!(!udp_binds_conflict(
            &owner,
            Some(addr(198, 51, 100, 20)),
            false,
        ));
    }

    #[test]
    fn udp_reuseport_requires_an_exact_reuseport_group() {
        let specific = Some(addr(127, 0, 0, 1));
        let plain = entry(specific, false);
        let reuse = entry(specific, true);

        assert!(udp_binds_conflict(&plain, specific, true));
        assert!(!udp_binds_conflict(&reuse, specific, true));
        assert!(udp_binds_conflict(&reuse, None, true));
    }

    fn loopback_socket() -> udp::Socket<'static> {
        udp::Socket::new(
            udp::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; 16]),
            udp::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; 16]),
        )
    }

    fn loopback_metadata() -> udp::UdpMetadata {
        udp::UdpMetadata {
            endpoint: IpEndpoint::new(addr(127, 0, 0, 1), 5000),
            local_address: Some(addr(127, 0, 0, 1)),
            meta: PacketMeta::default(),
        }
    }

    fn has_unique_loopback_target(
        sockets: &SocketSetWrapper<'_>,
        addr: IpAddress,
        port: u16,
    ) -> bool {
        sockets
            .with_unique_udp_loopback::<udp::Socket, _, _>(addr, port, |_| ())
            .is_some()
    }

    fn received_byte(sockets: &SocketSetWrapper<'_>, handle: SocketHandle) -> u8 {
        let mut set = sockets.inner.lock();
        let (payload, _) = set.get_mut::<udp::Socket>(handle).recv().unwrap();
        payload[0]
    }

    #[test]
    fn loopback_target_requires_one_matching_udp_binding() {
        let sockets = SocketSetWrapper::new();
        let loopback = addr(127, 0, 0, 1);
        let first = sockets.add(loopback_socket());
        sockets
            .udp_bind(first, loopback, 4000, true, false)
            .unwrap();
        assert!(has_unique_loopback_target(&sockets, loopback, 4000));
        assert!(!has_unique_loopback_target(
            &sockets,
            addr(127, 0, 0, 2),
            4000
        ));
        assert!(!has_unique_loopback_target(&sockets, loopback, 4001));

        let second = sockets.add(loopback_socket());
        sockets
            .udp_bind(second, loopback, 4000, true, false)
            .unwrap();
        assert!(!has_unique_loopback_target(&sockets, loopback, 4000));
        sockets.remove(first);
        assert!(has_unique_loopback_target(&sockets, loopback, 4000));

        let delivered =
            sockets.with_unique_udp_loopback::<udp::Socket, _, _>(loopback, 4000, |socket| {
                socket.loopback_enqueue_with(1, loopback_metadata(), |buf| buf[0] = b'b')
            });
        assert_eq!(delivered, Some(true));
        assert_eq!(received_byte(&sockets, second), b'b');
    }

    #[test]
    fn loopback_delivery_holds_bind_table_until_the_enqueue_finishes() {
        let sockets = SocketSetWrapper::new();
        let loopback = addr(127, 0, 0, 1);
        let first = sockets.add(loopback_socket());
        sockets
            .udp_bind(first, loopback, 4100, true, false)
            .unwrap();

        let delivered =
            sockets.with_unique_udp_loopback::<udp::Socket, _, _>(loopback, 4100, |socket| {
                // A concurrent close/rebind must wait for the in-flight
                // delivery instead of replacing the looked-up target.
                assert!(sockets.udp_binds.is_locked());
                assert!(sockets.inner.is_locked());
                socket.loopback_enqueue_with(1, loopback_metadata(), |buf| buf[0] = b'a')
            });
        assert_eq!(delivered, Some(true));

        // Closing and rebinding the same port must route the next delivery to
        // the current owner, never the removed handle.
        sockets.remove(first);
        assert!(!has_unique_loopback_target(&sockets, loopback, 4100));
        let second = sockets.add(loopback_socket());
        sockets
            .udp_bind(second, loopback, 4100, true, false)
            .unwrap();
        assert!(has_unique_loopback_target(&sockets, loopback, 4100));

        let delivered =
            sockets.with_unique_udp_loopback::<udp::Socket, _, _>(loopback, 4100, |socket| {
                socket.loopback_enqueue_with(1, loopback_metadata(), |buf| buf[0] = b'b')
            });
        assert_eq!(delivered, Some(true));
        assert_eq!(received_byte(&sockets, second), b'b');
    }

    #[test]
    fn concurrent_rebind_waits_for_in_flight_loopback_delivery() {
        let sockets = Arc::new(SocketSetWrapper::new());
        let loopback = addr(127, 0, 0, 1);
        let first = sockets.add(loopback_socket());
        sockets
            .udp_bind(first, loopback, 4200, true, false)
            .unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let delivery_sockets = Arc::clone(&sockets);
        let delivery = thread::spawn(move || {
            delivery_sockets.with_unique_udp_loopback::<udp::Socket, _, _>(
                loopback,
                4200,
                |socket| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    socket.loopback_enqueue_with(1, loopback_metadata(), |buf| buf[0] = b'a')
                },
            )
        });
        entered_rx.recv().unwrap();
        assert!(sockets.udp_binds.is_locked());
        assert!(sockets.inner.is_locked());

        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let rebind_sockets = Arc::clone(&sockets);
        let rebind = thread::spawn(move || {
            started_tx.send(()).unwrap();
            rebind_sockets.remove(first);
            let second = rebind_sockets.add(loopback_socket());
            rebind_sockets
                .udp_bind(second, loopback, 4200, true, false)
                .unwrap();
            done_tx.send(second).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "close/rebind completed while loopback delivery held the bind table"
        );

        release_tx.send(()).unwrap();
        assert_eq!(delivery.join().unwrap(), Some(true));
        let second = done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        rebind.join().unwrap();

        let delivered =
            sockets.with_unique_udp_loopback::<udp::Socket, _, _>(loopback, 4200, |socket| {
                socket.loopback_enqueue_with(1, loopback_metadata(), |buf| buf[0] = b'b')
            });
        assert_eq!(delivered, Some(true));
        assert_eq!(received_byte(&sockets, second), b'b');
    }
}
