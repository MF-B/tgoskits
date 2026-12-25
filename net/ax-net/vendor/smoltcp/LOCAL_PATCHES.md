# Local smoltcp patches

Vendored from `https://github.com/MF-B/smoltcp.git` at
`2f4d2a0d5831ce9e98d65776f43c1f552740c195` (0.13.1) for the tgoskits loopback
path. Only the files below differ from that revision:

- `src/iface/socket_set.rs`: add `SocketSet::try_get_mut` so the UDP fast path
  can drop a stale destination handle without panicking.
- `src/socket/udp.rs`: add `Socket::loopback_enqueue_with`, which enqueues an
  already-routed local datagram into the socket receive buffer while applying
  the same receive-limit accounting and `rx_waker` wakeup as `process()`; add
  its unit test.
- `examples/` and `tests/` are copied unchanged from upstream so the crate is
  self-contained.

The fast path is only entered by ax-net for IPv4 source/destination in
`127/8`, a non-corked send, and a uniquely bound destination UDP port. It
falls back to the normal route/interface path when the destination receive
buffer is full or the bind is ambiguous. IPv4 headers, TCP, ICMP, IPv6, raw
sockets and all non-loopback traffic still use the original smoltcp paths.
