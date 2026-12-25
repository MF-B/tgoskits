//! Shared buffer sizes and queue limits.
//!
//! These constants define ax-net's default memory budget for protocol sockets,
//! smoltcp packet buffers, listen queues, and pending ARP packets. They are
//! intentionally centralized so embedded targets can
//! audit memory growth without chasing per-protocol magic numbers.
//!
//! # Sizing Policy
//!
//! The values favor predictable bounded memory over unbounded allocation. Socket
//! buffers are large enough for common POSIX workloads. Hardware queue and DMA
//! ring capacities come from `NetPollGroupParts` rather than protocol-layer
//! constants. If a value is raised, consider the total cost across all sockets,
//! not only the cost of one queue.

/// Link MTU assumed for physical Ethernet devices.
pub const STANDARD_MTU: usize = 1500;

/// Largest IP packet accepted by the smoltcp-facing `Router` device.
///
/// The single smoltcp `Interface` needs one MTU for all destinations.  Using a
/// jumbo value here lets local loopback carry large UDP datagrams without IP
/// fragmentation; the router fragments IPv4 unicast before physical egress and
/// `DeviceHandle` still enforces [`STANDARD_MTU`] on physical devices.
pub const ROUTER_MTU: usize = 65535;

pub const TCP_RX_BUF_LEN: usize = 256 * 1024;
pub const TCP_TX_BUF_LEN: usize = 256 * 1024;
pub const UDP_RX_BUF_LEN: usize = 64 * 1024;
pub const UDP_TX_BUF_LEN: usize = 1024 * 1024;
/// Bound the number of datagrams independently of payload, including empty ones.
pub const UDP_RX_BYTES_PER_PACKET_SLOT: usize = 256;
/// Local UDP request ceiling before Linux-style doubling (8 MiB effective).
pub const SO_RCVBUF_REQUEST_MAX: usize = 4 * 1024 * 1024;
/// Minimum effective UDP receive buffer in bytes.
pub const SO_RCVBUF_MIN: usize = 2_304;
pub const RAW_RX_BUF_LEN: usize = 64 * 1024;
pub const RAW_TX_BUF_LEN: usize = 64 * 1024;
pub const LISTEN_QUEUE_SIZE: usize = 512;

pub const SOCKET_BUFFER_SIZE: usize = 64;

/// Number of outbound packets that can be queued while waiting for ARP
/// resolution of the next hop.
///
/// 32 was too small in practice: applications that fan out 10-20 concurrent
/// TCP connections at startup (browsers, HTTP clients, CLIs that talk to an
/// AI/cloud API) overflow the queue with their first SYN burst before the
/// gateway ARP reply arrives, and the excess packets are silently dropped.
/// Long-running streams that outlive [`NEIGHBOR_TTL`] also re-enter the
/// queue when the cached neighbour expires mid-flow.
///
/// 128 slots (~189 KiB at 1514 bytes per packet) covers the bursts these
/// applications produce while keeping the boot-time heap footprint small
/// enough for the 128 MiB QEMU defaults that the test rigs use.
pub const ETHERNET_MAX_PENDING_PACKETS: usize = 128;
