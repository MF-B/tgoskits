#!/usr/bin/env python3
"""Measure UDP SO_RCVBUF and queued datagrams on Linux IPv4 loopback."""

import platform
import socket
from pathlib import Path

SMALL = 8 * 1024
LARGE = 128 * 1024
PAYLOAD_BYTES = 1024
BATCH = tuple(
    sequence.to_bytes(4, "big") + bytes([sequence & 0xFF]) * (PAYLOAD_BYTES - 4)
    for sequence in range(192)
)


def receiver():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("127.0.0.1", 0))
    sock.setblocking(False)
    return sock


def set_capacity(sock, request, rmem_max):
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, request)
    capacity = sock.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)
    expected = 2 * min(request, rmem_max)
    if capacity != expected:
        raise RuntimeError(f"request={request}: expected readback={expected}, got {capacity}")
    return capacity


def enqueue(sender, *receivers):
    endpoints = [sock.getsockname() for sock in receivers]
    for payload in BATCH:
        for endpoint in endpoints:
            sender.sendto(payload, endpoint)


def drain(sock):
    packets = []
    while True:
        try:
            payload = sock.recv(65_535)
        except BlockingIOError:
            break
        packets.append(payload)
    if tuple(packets) != BATCH[:len(packets)]:
        raise RuntimeError("received datagrams differ in sequence, length or content")
    return packets


def summarize(label, packets):
    size = sum(map(len, packets))
    print(f"{label}: packets={len(packets)}, payload_bytes={size}")
    return size


def main():
    if platform.system() != "Linux":
        raise SystemExit("run this comparison on Linux")
    rmem_default = int(Path("/proc/sys/net/core/rmem_default").read_text())
    rmem_max = int(Path("/proc/sys/net/core/rmem_max").read_text())
    print(f"Linux {platform.release()} UDP/IPv4 127.0.0.1")
    print(f"rmem_default={rmem_default}, rmem_max={rmem_max}")
    print(f"batch: datagrams={len(BATCH)}, payload_each={PAYLOAD_BYTES}")
    if rmem_max < LARGE:
        raise SystemExit("rmem_max must reach 131072 bytes for the unclamped comparison")

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
        with receiver() as small, receiver() as large:
            small_capacity = set_capacity(small, SMALL, rmem_max)
            large_capacity = set_capacity(large, LARGE, rmem_max)
            print(f"small: request={SMALL}, readback={small_capacity}")
            print(f"large: request={LARGE}, readback={large_capacity}")

            changed_request = 2 * SMALL
            changed = set_capacity(small, changed_request, rmem_max)
            peer = large.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)
            if peer != large_capacity:
                raise RuntimeError("changing the small socket changed the other socket")
            print(f"independence: small_request={changed_request}, small_readback={changed}, "
                  f"large_readback={peer}")
            set_capacity(small, SMALL, rmem_max)

            enqueue(sender, small, large)
            small_packets = drain(small)
            large_packets = drain(large)
            summarize("delayed_read.small", small_packets)
            large_size = summarize("delayed_read.large", large_packets)
            if not 0 < len(small_packets) < len(large_packets) or large_size <= 64 * 1024:
                raise RuntimeError("large socket did not queue more datagrams and exceed 64 KiB")

        with receiver() as shrinking, receiver() as reference:
            set_capacity(shrinking, LARGE, rmem_max)
            set_capacity(reference, LARGE, rmem_max)
            enqueue(sender, shrinking, reference)

            before = drain(reference)
            before_size = summarize("shrink.large_reference", before)
            if before_size <= small_capacity:
                raise RuntimeError("shrink case did not queue more than the small capacity")
            changed = set_capacity(shrinking, SMALL, rmem_max)
            print(f"shrink: request={SMALL}, readback={changed}")
            preserved = drain(shrinking)
            summarize("shrink.retained", preserved)
            if preserved != before:
                raise RuntimeError("shrinking changed the contents or order of queued datagrams")

            enqueue(sender, shrinking)
            refilled = drain(shrinking)
            summarize("shrink.after_refill", refilled)
            if refilled != small_packets:
                raise RuntimeError("the refilled socket does not match the original small queue")

    print("PASS: doubled readback, independent sockets, delayed read and shrink preservation")


if __name__ == "__main__":
    main()
