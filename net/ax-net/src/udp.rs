//! UDP socket implementation.
//!
//! UDP sockets wrap smoltcp datagram sockets with POSIX-style bind/connect,
//! per-address port ownership, connected-peer filtering, route-aware source
//! selection, and MSG_MORE corking for datagram coalescing.
//!
//! # Bind And Routing Semantics
//!
//! Public binds are checked through `SocketSetWrapper` so wildcard and specific
//! address conflicts match Linux expectations. When a socket is connected or
//! sends to a destination, the control plane selects the source address and
//! device binding from the route table unless the socket was explicitly bound
//! to a concrete local address/interface.
//!
//! # Datagram Semantics
//!
//! smoltcp stores UDP payload plus metadata, while the POSIX surface exposes
//! per-call source addresses, `MSG_TRUNC`, `MSG_PEEK`, `MSG_DONTWAIT`, and
//! `MSG_MORE`. This module is responsible for preserving message boundaries and
//! for filtering connected sockets to their expected peer.
//!
//! # Polling
//!
//! UDP send/recv operations request the unique protocol executor after socket
//! state changes. They do not run the interface poll loop directly.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    task::Waker,
};

use ax_io::prelude::*;
use ax_sync::{Mutex, RawSpinLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use smoltcp::{
    iface::SocketHandle,
    phy::PacketMeta,
    socket::udp::{self as smol, UdpMetadata},
    storage::PacketMetadata,
    wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol},
};

use crate::{
    ConnectStatus, IpCmsg, NetError, NetResult, ReadinessVersion, RecvFlags, RecvOptions,
    SOCKET_SET, SendFlags, SendOptions, Shutdown, SocketAddrEx, SocketDeferPollWake, SocketOps,
    addr::allocate_ephemeral_port,
    config::{DeviceBinding, InterfaceId},
    consts::{
        SO_RCVBUF_MIN, SO_RCVBUF_REQUEST_MAX, UDP_RX_BUF_LEN, UDP_RX_BYTES_PER_PACKET_SLOT,
        UDP_TX_BUF_LEN,
    },
    flush_egress,
    general::GeneralOptions,
    get_control, interface_by_id,
    ip_tos::{EgressIpTosKey, clear_egress_ip_tos, set_egress_ip_tos},
    options::{
        Configurable, GetSocketOption, Ipv4MulticastInterface, Ipv4MulticastMembership,
        SetSocketOption,
    },
    request_poll,
    rx_meta::{ReceivedTrafficClass, received_traffic_class},
};

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = RCV_SHUTDOWN | SEND_SHUTDOWN;

/// Buffered state for MSG_MORE corking: captures the target endpoint
/// and source address at the first MSG_MORE call so the merged datagram
/// is always delivered to the correct peer regardless of subsequent
/// calls' addresses.
struct CorkState {
    buf: Vec<u8>,
    remote: IpEndpoint,
    source: IpAddress,
}

#[derive(Default)]
struct Ipv4MulticastState {
    output: Ipv4MulticastInterface,
    memberships: Vec<(Ipv4Addr, InterfaceId)>,
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    /// Handle into the global smoltcp socket set.
    handle: SocketHandle,
    /// Serializes the multi-step public bind transaction.
    bind_lock: Mutex<()>,
    /// Bound local endpoint as exposed by POSIX socket calls.
    local_addr: Mutex<Option<IpEndpoint>>,
    /// Connected remote endpoint plus selected source address.
    peer_addr: Mutex<Option<(IpEndpoint, IpAddress)>>,
    /// Permanent shutdown bits, published before waking local waiters.
    shutdown_state: AtomicU8,
    /// Effective `SO_RCVBUF`: the payload byte budget of the receive queue.
    rx_capacity: AtomicUsize,
    rx_resize_pending: AtomicBool,
    /// Shared socket options and blocking helpers.
    general: GeneralOptions,
    /// Multiplexes protocol and timer wakeups to owned poll registrations.
    poll_state: Arc<PollSet>,
    /// Generation published for each socket readiness wake.
    readiness_version: ReadinessVersion,
    /// Egress IP_TOS policies registered for recently used UDP destinations.
    tos_keys: RawSpinLock<Vec<EgressIpTosKey>>,
    /// MSG_MORE corking state: captures endpoint at first MSG_MORE
    /// so the merged datagram always goes to the correct peer.
    // Linux serializes UDP corking with the process-context socket lock. This
    // state may remain held while the global protocol socket is contended, so
    // it must be sleepable rather than an IRQ-disabling raw spin lock.
    // It also serializes sends with write shutdown. When both are needed,
    // peer_addr precedes cork; neither lock may be held across poll wakeups.
    cork: Mutex<Option<CorkState>>,
    /// Membership changes precede service/socket-set locks; the poller never
    /// takes this lock. Each entry owns one shared interface membership.
    multicast: Mutex<Ipv4MulticastState>,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    pub fn new() -> Self {
        Self {
            handle: SOCKET_SET.add(smol::Socket::new(
                rx_packet_buffer(UDP_RX_BUF_LEN, 0),
                tx_packet_buffer(),
            )),
            bind_lock: Mutex::new(()),
            local_addr: Mutex::new(None),
            peer_addr: Mutex::new(None),
            shutdown_state: AtomicU8::new(0),
            rx_capacity: AtomicUsize::new(UDP_RX_BUF_LEN),
            rx_resize_pending: AtomicBool::new(false),

            general: GeneralOptions::new(2, 2, 17), // SOCK_DGRAM
            poll_state: Arc::new(PollSet::new()),
            readiness_version: ReadinessVersion::new(),
            tos_keys: RawSpinLock::new(Vec::new()),
            cork: Mutex::new(None),
            multicast: Mutex::new(Ipv4MulticastState::default()),
        }
    }

    /// Returns the latest readiness wake generation for edge-triggered pollers.
    pub fn readiness_version(&self) -> u64 {
        self.readiness_version.current()
    }

    /// Restricts this socket to one interface for route selection.
    pub fn bind_device(&self, interface_id: InterfaceId) -> NetResult {
        if interface_by_id(interface_id).is_none() {
            return Err(NetError::NoSuchDevice);
        }
        self.general.set_device_binding(DeviceBinding {
            bound_if: Some(interface_id),
        });
        Ok(())
    }

    /// Borrows the underlying smoltcp UDP socket by handle.
    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.handle, f)
    }

    /// Returns the connected peer and cached source address.
    fn remote_endpoint(&self) -> NetResult<(IpEndpoint, IpAddress)> {
        let (endpoint, source) = match self.peer_addr.try_lock() {
            Some(addr) => addr.ok_or(NetError::NotConnected)?,
            None => return Err(NetError::NotConnected),
        };
        if endpoint.addr.is_multicast() {
            Ok((endpoint, self.send_source_for_remote(&endpoint.addr)?))
        } else {
            Ok((endpoint, source))
        }
    }

    /// Selects the source address used to reach `remote`.
    fn source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        Ok(get_control()
            .select_route_with_binding(remote, self.general.device_binding())?
            .source)
    }

    fn send_source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        if let IpAddress::Ipv4(group) = remote
            && group.is_multicast()
        {
            let output = self.multicast.lock().output;
            return self
                .resolve_multicast_interface(*group, output)
                .map(|(_, source)| source);
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok(local_ep.addr)
        } else {
            self.source_for_remote(remote)
        }
    }

    fn source_and_binding_update_for_remote(
        &self,
        remote: &IpAddress,
    ) -> NetResult<(IpAddress, bool)> {
        if remote.is_multicast() {
            return Ok((self.send_source_for_remote(remote)?, false));
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok((local_ep.addr, false))
        } else {
            Ok((self.source_for_remote(remote)?, true))
        }
    }

    fn track_egress_ip_tos(&self, local_addr: Option<IpAddress>, remote: IpEndpoint) {
        let tos = self.general.ip_tos();
        if tos == 0 {
            return;
        }
        let Some(local_addr) = local_addr else {
            return;
        };
        let Some(local) = self.local_addr.lock().map(|endpoint| IpEndpoint {
            addr: local_addr,
            port: endpoint.port,
        }) else {
            return;
        };
        let Some(key) = EgressIpTosKey::exact(IpProtocol::Udp, local, remote) else {
            return;
        };

        let mut keys = self.tos_keys.lock();
        if !keys.contains(&key) {
            keys.push(key);
        }
        set_egress_ip_tos(key, tos);
    }

    fn sync_tracked_egress_ip_tos(&self) {
        let tos = self.general.ip_tos();
        for key in self.tos_keys.lock().iter().copied() {
            set_egress_ip_tos(key, tos);
        }
    }

    fn clear_tracked_egress_ip_tos(&self) {
        for key in self.tos_keys.lock().drain(..) {
            clear_egress_ip_tos(key);
        }
    }

    fn resolve_multicast_interface(
        &self,
        group: Ipv4Addr,
        selection: Ipv4MulticastInterface,
    ) -> NetResult<(InterfaceId, IpAddress)> {
        let binding = self.general.device_binding();
        let selected = if let Some(interface_id) = selection.interface {
            Some(interface_id)
        } else if !selection.address.is_unspecified() {
            get_control()
                .local_binding_for(&IpListenEndpoint {
                    addr: Some(IpAddress::Ipv4(selection.address)),
                    port: 0,
                })?
                .bound_if
        } else {
            binding.bound_if
        };
        let interface_id = match selected {
            Some(interface_id) => interface_id,
            None => get_control().select_route(&IpAddress::Ipv4(group))?.interface_id,
        };
        if binding.bound_if.is_some_and(|bound| bound != interface_id) {
            return Err(NetError::InvalidInput);
        }
        let interface = interface_by_id(interface_id).ok_or(NetError::NoSuchDevice)?;
        let source = interface.ipv4.ok_or(NetError::NoSuchDeviceOrAddress)?.address.address();
        Ok((interface_id, IpAddress::Ipv4(source)))
    }

    fn add_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let (interface_id, _) =
            self.resolve_multicast_interface(request.group, request.interface)?;
        let mut multicast = self.multicast.lock();
        let membership = (request.group, interface_id);
        if multicast.memberships.contains(&membership) {
            return Err(NetError::AddrInUse);
        }
        crate::get_service().join_ipv4_multicast(request.group, interface_id)?;
        multicast.memberships.push(membership);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn drop_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let interface_id = if request.interface == Ipv4MulticastInterface::default() {
            None
        } else {
            Some(self.resolve_multicast_interface(request.group, request.interface)?.0)
        };
        let mut multicast = self.multicast.lock();
        let index = multicast.memberships.iter().position(|(group, id)| {
            *group == request.group && interface_id.is_none_or(|selected| selected == *id)
        }).ok_or(NetError::NoSuchDeviceOrAddress)?;
        let (group, interface_id) = multicast.memberships.swap_remove(index);
        crate::get_service().leave_ipv4_multicast(group, interface_id);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn leave_ipv4_memberships(&self) {
        let memberships = core::mem::take(&mut self.multicast.lock().memberships);
        if memberships.is_empty() {
            return;
        }
        {
            let mut service = crate::get_service();
            for (group, interface_id) in memberships {
                service.leave_ipv4_multicast(group, interface_id);
            }
        }
        request_poll();
    }
}

impl Configurable for UdpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    **ttl = socket.hop_limit().unwrap_or(64);
                });
            }
            O::SendBuffer(size) => {
                **size = UDP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = self.rx_capacity.load(Ordering::Relaxed);
            }
            O::Ipv4MulticastInterface(interface) => {
                **interface = self.multicast.lock().output;
            }
            O::Ipv4MulticastTtl(ttl) => {
                **ttl = self.with_smol_socket(|socket| socket.multicast_hop_limit());
            }
            O::Ipv4MulticastLoop(enabled) => {
                **enabled = self.with_smol_socket(|socket| socket.multicast_loop());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        if let O::IpTos(tos) = option {
            self.general.set_ip_tos(*tos);
            self.sync_tracked_egress_ip_tos();
            return Ok(true);
        }

        if let O::ReceiveBuffer(requested) = option {
            self.set_receive_buffer(*requested);
            return Ok(true);
        }

        if self.general.set_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    socket.set_hop_limit(Some(*ttl));
                });
            }
            O::Ipv4MulticastInterface(interface) => {
                if *interface != Ipv4MulticastInterface::default() {
                    self.resolve_multicast_interface(Ipv4Addr::new(224, 0, 0, 1), *interface)?;
                }
                self.multicast.lock().output = *interface;
            }
            O::Ipv4MulticastTtl(ttl) => {
                self.with_smol_socket(|socket| socket.set_multicast_hop_limit(*ttl));
            }
            O::Ipv4MulticastLoop(enabled) => {
                self.with_smol_socket(|socket| socket.set_multicast_loop(*enabled));
            }
            O::AddIpv4Membership(request) => self.add_ipv4_membership(*request)?,
            O::DropIpv4Membership(request) => self.drop_ipv4_membership(*request)?,
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for UdpSocket {
    /// Binds the UDP socket and records public port ownership.
    fn bind(&self, local_addr: SocketAddrEx) -> NetResult {
        let mut local_addr = local_addr.into_ip()?;
        let _bind_guard = self.bind_lock.lock();

        if self.local_addr.lock().is_some() {
            return Err(NetError::InvalidInput);
        }
        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port()?);
        }

        let local_endpoint = IpEndpoint::from(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };
        let binding = if endpoint.addr.is_some_and(|address| address.is_multicast()) {
            DeviceBinding::default()
        } else {
            get_control().local_binding_for(&endpoint)?
        };

        self.with_smol_socket(|socket| {
            socket.bind(endpoint).map_err(|e| match e {
                smol::BindError::InvalidState => NetError::InvalidInput,
                smol::BindError::Unaddressable => NetError::ConnectionRefused,
            })
        })?;
        if let Err(err) = SOCKET_SET.udp_bind(
            self.handle,
            local_endpoint.addr,
            local_endpoint.port,
            self.general.reuse_port(),
            self.general.reuse_address(),
        ) {
            self.with_smol_socket(|socket| socket.close());
            return Err(err);
        }
        if binding.bound_if.is_some() {
            self.general.set_device_binding(binding);
        }

        *self.local_addr.lock() = Some(local_endpoint);
        info!("UDP socket {}: bound on {}", self.handle, endpoint);
        Ok(())
    }

    /// Stores a default peer and source address for connected UDP semantics.
    fn start_connect(&self, remote_addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let remote_addr = remote_addr.into_ip()?;
        let mut guard = self.peer_addr.lock();

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }

        let remote_addr = IpEndpoint::from(remote_addr);
        let local_port = self.local_addr.lock().map_or(0, |endpoint| endpoint.port);
        let (src, should_update_binding) =
            self.source_and_binding_update_for_remote(&remote_addr.addr)?;

        *guard = Some((remote_addr, src));

        if should_update_binding {
            self.general
                .set_device_binding(get_control().local_binding_for(&IpListenEndpoint {
                    addr: Some(src),
                    port: local_port,
                })?);
        }

        debug!("UDP socket {}: connected to {}", self.handle, remote_addr);
        Ok(ConnectStatus::Connected)
    }

    /// Sends one datagram, or appends to/flushed a MSG_MORE corked datagram.
    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        // MSG_OOB is only valid on stream sockets (SOCK_STREAM), not DGRAM.
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        // MSG_MORE buffers one datagram, bounded by its IP/UDP length fields
        // as well as the socket's TX capacity.
        let more = options.flags.contains(SendFlags::MORE);

        if more {
            let (remote_addr, source_addr) = match options.to.clone() {
                Some(addr) => {
                    let addr = IpEndpoint::from(addr.into_ip()?);
                    let src = self.send_source_for_remote(&addr.addr)?;
                    (addr, src)
                }
                None => match self.remote_endpoint() {
                    Ok((endpoint, src)) => (endpoint, src),
                    Err(_) => return Err(NetError::DestAddrRequired),
                },
            };
            if remote_addr.port == 0 || remote_addr.addr.is_unspecified() {
                return Err(NetError::InvalidInput);
            }
            let mut cork = self.cork.lock();
            let remote = cork.as_ref().map_or(remote_addr, |pending| pending.remote);
            let previous = cork.as_ref().map_or(0, |pending| pending.buf.len());
            let len = src.remaining();
            let total = previous.checked_add(len).ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
                return Err(NetError::BrokenPipe);
            }
            let mut tmp = alloc::vec![0u8; len];
            let read = src.read(&mut tmp)?;
            if cork.is_none() {
                *cork = Some(CorkState {
                    buf: tmp[..read].to_vec(),
                    remote: remote_addr,
                    source: source_addr,
                });
            } else {
                cork.as_mut().unwrap().buf.extend_from_slice(&tmp[..read]);
            }
            return Ok(read);
        }

        // Resolve destination for direct send or cork flush.
        // None means unconnected socket without explicit destination;
        // the poller closure checks cork before demanding an address.
        let resolved = match options.to.clone() {
            Some(addr) => {
                let addr = IpEndpoint::from(addr.into_ip()?);
                let src = self.send_source_for_remote(&addr.addr)?;
                Some((addr, src))
            }
            None => self.remote_endpoint().ok(),
        };

        request_poll();
        let mut cork_guard = self.cork.lock();
        // When flushing corked data, always use the endpoint captured
        // at the first MSG_MORE call (matching Linux semantics).
        let (endpoint, local_addr, payload_len) = if let Some(ref c) = *cork_guard {
            let total = c
                .buf
                .len()
                .checked_add(src.remaining())
                .ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(c.remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            (c.remote, Some(c.source), total)
        } else {
            match resolved {
                Some((remote, source)) => {
                    if remote.port == 0 || remote.addr.is_unspecified() {
                        return Err(NetError::InvalidInput);
                    }
                    if src.remaining() > max_payload_len(remote.addr) {
                        return Err(NetError::MessageTooLong);
                    }
                    (remote, Some(source), src.remaining())
                }
                None => return Err(NetError::DestAddrRequired),
            }
        };
        if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
            return Err(NetError::BrokenPipe);
        }
        let result = self.with_smol_socket(|socket| {
            if !socket.is_open() {
                // not connected
                Err(NetError::NotConnected)
            } else if !socket.can_send() {
                Err(NetError::WouldBlock)
            } else {
                self.track_egress_ip_tos(local_addr, endpoint);
                // UDP allows zero-length payloads (IP header + UDP header only).
                if payload_len == 0 {
                    socket
                        .send(
                            0,
                            UdpMetadata {
                                endpoint,
                                local_address: local_addr,
                                meta: PacketMeta::default(),
                            },
                        )
                        .map_err(|e| match e {
                            smol::SendError::BufferFull => NetError::WouldBlock,
                            smol::SendError::Unaddressable => NetError::ConnectionRefused,
                        })?;
                    *cork_guard = None;
                    return Ok(0);
                }
                let buf = socket
                    .send(
                        payload_len,
                        UdpMetadata {
                            endpoint,
                            local_address: local_addr,
                            meta: PacketMeta::default(),
                        },
                    )
                    .map_err(|e| match e {
                        smol::SendError::BufferFull => NetError::WouldBlock,
                        smol::SendError::Unaddressable => NetError::ConnectionRefused,
                    })?;
                let mut total_written = 0;
                let mut cur_read = 0;
                if let Some(ref c) = *cork_guard {
                    let n = c.buf.len().min(buf.len());
                    buf[..n].copy_from_slice(&c.buf[..n]);
                    total_written += n;
                }
                if total_written < buf.len() {
                    cur_read = src.read(&mut buf[total_written..])?;
                    total_written += cur_read;
                }
                assert_eq!(total_written, buf.len());
                // Success — clear cork state.
                *cork_guard = None;
                // Return only bytes consumed from the *current* user buffer.
                Ok(cur_read)
            }
        })?;
        request_poll();
        Ok(result)
    }

    /// Receives one datagram while honoring peer filters and recv flags.
    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        enum ExpectedRemote<'a> {
            Any(&'a mut SocketAddrEx),
            AnyDiscard,
            Expecting(IpEndpoint),
        }
        let mut expected_remote = match options.from.as_deref_mut() {
            Some(addr) => ExpectedRemote::Any(addr),
            None => match self.remote_endpoint() {
                Ok((endpoint, _)) => ExpectedRemote::Expecting(endpoint),
                Err(_) => ExpectedRemote::AnyDiscard,
            },
        };

        let consumes = !options.flags.contains(RecvFlags::PEEK);
        request_poll();
        let result = self.with_smol_socket(|socket| {
            if !socket.can_recv() {
                // Linux dequeues datagrams before considering SHUT_RD. Its
                // empty-queue EOF path is reached only by blocking receives;
                // MSG_DONTWAIT and O_NONBLOCK still report EAGAIN.
                if self.shutdown_state.load(Ordering::Acquire) & RCV_SHUTDOWN != 0
                    && !self.general.nonblocking()
                    && !options.flags.contains(RecvFlags::DONTWAIT)
                {
                    if let Some(no_source) = options.no_source.as_deref_mut() {
                        *no_source = true;
                    }
                    Ok(0)
                } else {
                    Err(NetError::WouldBlock)
                }
            } else {
                let result = if options.flags.contains(RecvFlags::PEEK) {
                    socket.peek().map(|(data, meta)| (data, *meta))
                } else {
                    socket.recv()
                };
                match result {
                    Ok((src, meta)) => {
                        match &mut expected_remote {
                            ExpectedRemote::Any(remote_addr) => {
                                **remote_addr = SocketAddrEx::Ip(meta.endpoint.into());
                            }
                            ExpectedRemote::AnyDiscard => {
                                // recv() with no addr buffer and no peer — accept from any
                            }
                            ExpectedRemote::Expecting(expected) => {
                                if (!expected.addr.is_unspecified()
                                    && expected.addr != meta.endpoint.addr)
                                    || (expected.port != 0 && expected.port != meta.endpoint.port)
                                {
                                    return Err(NetError::WouldBlock);
                                }
                            }
                        }
                        if let Some(no_source) = options.no_source.as_deref_mut() {
                            *no_source = false;
                        }

                        let read = dst.write(src)?;
                        if read < src.len() {
                            warn!("UDP message truncated: {} -> {} bytes", src.len(), read);
                            if let Some(ref mut truncated) = options.truncated {
                                **truncated = true;
                            }
                        }

                        if let Some(cmsg) = options.cmsg.as_deref_mut()
                            && let Some(traffic_class) = received_traffic_class(meta.meta)
                        {
                            match traffic_class {
                                ReceivedTrafficClass::Ipv4(tos)
                                    if self.general.recv_traffic_class() =>
                                {
                                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tos)));
                                }
                                ReceivedTrafficClass::Ipv4(tos) if self.general.recv_tos() => {
                                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(tos)));
                                }
                                ReceivedTrafficClass::Ipv6(tclass)
                                    if self.general.recv_traffic_class() =>
                                {
                                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tclass)));
                                }
                                _ => {}
                            }
                        }

                        Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                            src.len()
                        } else {
                            read
                        })
                    }
                    Err(smol::RecvError::Exhausted) => Err(NetError::WouldBlock),
                    Err(smol::RecvError::Truncated) => {
                        unreachable!("UDP socket recv never returns Err(Truncated)")
                    }
                }
            }
        });
        if consumes && self.rx_resize_pending.load(Ordering::Relaxed) {
            self.with_smol_socket(|socket| self.resize_rx_buffer(socket));
        }
        result
    }

    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        match self.local_addr.try_lock() {
            Some(addr) => addr
                .map(Into::into)
                .map(SocketAddrEx::Ip)
                .ok_or(NetError::NotConnected),
            None => Err(NetError::NotConnected),
        }
    }

    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        self.remote_endpoint()
            .map(|it| it.0.into())
            .map(SocketAddrEx::Ip)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult {
        let mut shutdown = 0;
        if how.has_read() {
            shutdown |= RCV_SHUTDOWN;
        }
        if how.has_write() {
            shutdown |= SEND_SHUTDOWN;
        }
        let connected = {
            let peer = self.peer_addr.lock();
            let mut cork = self.cork.lock();
            if how.has_write() {
                *cork = None;
            }
            self.shutdown_state.fetch_or(shutdown, Ordering::Release);
            peer.is_some()
        };

        let mut events = IoEvents::empty();
        events.set(IoEvents::IN | IoEvents::RDHUP, how.has_read());
        events.set(IoEvents::OUT, how.has_write());
        events.set(
            IoEvents::HUP,
            self.shutdown_state.load(Ordering::Acquire) == SHUTDOWN_MASK,
        );
        self.readiness_version.publish();
        // SAFETY: permanent state is published and no socket lock is held.
        // Every blocked receiver must observe EOF, including exclusive ones.
        unsafe { self.poll_state.wake_all(events) };

        // Linux inet_shutdown applies the flags and wakes waiters even when
        // an unconnected UDP socket reports ENOTCONN to the shutdown caller.
        if connected {
            Ok(())
        } else {
            Err(NetError::NotConnected)
        }
    }
}

impl Pollable for UdpSocket {
    fn poll(&self) -> IoEvents {
        request_poll();
        let shutdown = self.shutdown_state.load(Ordering::Acquire);
        let mut events = IoEvents::empty();
        self.with_smol_socket(|socket| {
            if self.rx_resize_pending.load(Ordering::Relaxed) {
                self.resize_rx_buffer(socket);
            }
            events.set(
                IoEvents::IN,
                socket.can_recv() || shutdown & RCV_SHUTDOWN != 0,
            );
            events.set(
                IoEvents::OUT,
                socket.can_send() || shutdown & SEND_SHUTDOWN != 0,
            );
        });
        events.set(IoEvents::RDHUP, shutdown & RCV_SHUTDOWN != 0);
        events.set(IoEvents::HUP, shutdown == SHUTDOWN_MASK);
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { sink.register_exclusive(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }
}

impl UdpSocket {
    /// Applies a `SO_RCVBUF` request with Linux's cap, doubling and minimum.
    fn set_receive_buffer(&self, requested: usize) {
        let capacity = requested
            .min(SO_RCVBUF_REQUEST_MAX)
            .saturating_mul(2)
            .max(SO_RCVBUF_MIN);
        self.rx_capacity.store(capacity, Ordering::Relaxed);
        self.with_smol_socket(|socket| self.resize_rx_buffer(socket));
    }

    /// Moves the queued datagrams into a receive buffer sized for
    /// `rx_capacity`, or for exactly the queued bytes while they exceed it.
    /// Records whether another resize is still needed.
    fn resize_rx_buffer(&self, socket: &mut smol::Socket<'_>) {
        let target = self.rx_capacity.load(Ordering::Relaxed);
        let physical = socket.payload_recv_capacity();
        let capacity = target.max(socket.recv_queue());
        // smoltcp cannot move TX datagrams into another socket, so rebuilding
        // waits until the protocol executor has dispatched them. `send_queue`
        // counts payload bytes only, so a queued zero-length datagram is not
        // detected and would be dropped by the rebuild.
        if capacity != physical && socket.send_queue() == 0 {
            let mut packets = Vec::new();
            while let Ok((payload, meta)) = socket.recv() {
                packets.push((payload.to_vec(), meta));
            }
            let mut rx_buffer = rx_packet_buffer(capacity, packets.len());
            for (payload, meta) in packets {
                rx_buffer
                    .enqueue(payload.len(), meta)
                    .expect("a fresh buffer holds the queued payload contiguously")
                    .copy_from_slice(&payload);
            }
            let mut rebuilt = smol::Socket::new(rx_buffer, tx_packet_buffer());
            if socket.is_open() {
                rebuilt
                    .bind(socket.endpoint())
                    .expect("an open socket has a bindable endpoint");
            }
            rebuilt.set_hop_limit(socket.hop_limit());
            rebuilt.set_multicast_hop_limit(socket.multicast_hop_limit());
            rebuilt.set_multicast_loop(socket.multicast_loop());
            *socket = rebuilt;
            // The old socket's waker registrations were dropped with it.
            self.register_smol_wakers(socket, IoEvents::IN | IoEvents::OUT);
        }
        let applied = socket.payload_recv_capacity() == target;
        self.rx_resize_pending.store(!applied, Ordering::Relaxed);
    }

    fn register_smol_wakers(&self, socket: &mut smol::Socket<'_>, events: IoEvents) {
        if events.contains(IoEvents::IN) {
            socket.register_recv_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                self.poll_state.clone(),
                IoEvents::IN,
                self.readiness_version.clone(),
            ))));
        }
        if events.contains(IoEvents::OUT) {
            socket.register_send_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                self.poll_state.clone(),
                IoEvents::OUT,
                self.readiness_version.clone(),
            ))));
        }
    }

    fn arm_poll_sources(&self, events: IoEvents) {
        self.with_smol_socket(|socket| self.register_smol_wakers(socket, events));
        if events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.general
                .register_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    events,
                    self.readiness_version.clone(),
                ))));
        }
    }
}

impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        // Dispatch any datagram still queued in the TX buffer to its destination
        // while the socket is still open, so a send immediately followed by close
        // is not lost (Linux keeps the datagram in the peer's receive buffer).
        // smoltcp's `close()` drops the send buffer, so this must run before it.
        flush_egress();
        self.with_smol_socket(|socket| socket.close());
        self.leave_ipv4_memberships();
        self.clear_tracked_egress_ip_tos();
        SOCKET_SET.remove(self.handle);
    }
}

fn rx_packet_buffer(payload_capacity: usize, queued_packets: usize) -> smol::PacketBuffer<'static> {
    let slots = payload_capacity
        .div_ceil(UDP_RX_BYTES_PER_PACKET_SLOT)
        .max(queued_packets)
        .max(1);
    smol::PacketBuffer::new(
        vec![PacketMetadata::EMPTY; slots],
        vec![0; payload_capacity],
    )
}

fn tx_packet_buffer() -> smol::PacketBuffer<'static> {
    smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN])
}

fn get_ephemeral_port() -> NetResult<u16> {
    allocate_ephemeral_port(|port| {
        SOCKET_SET.udp_port_available(IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED), port)
    })
}

fn max_payload_len(remote: IpAddress) -> usize {
    // IPv4's total length includes the minimum 20-byte IP header, whereas
    // IPv6's payload length starts after its fixed header. UDP uses 8 bytes.
    let protocol_limit = match remote {
        IpAddress::Ipv4(_) => u16::MAX as usize - 20 - 8,
        IpAddress::Ipv6(_) => u16::MAX as usize - 8,
    };
    protocol_limit.min(UDP_TX_BUF_LEN)
}

#[cfg(test)]
mod tests {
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
}
