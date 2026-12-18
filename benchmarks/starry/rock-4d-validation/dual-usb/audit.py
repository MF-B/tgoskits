"""Check a single live stream across ESP32-C3 detach/reattach cycles, offline."""
import argparse
from pathlib import Path
import re

from verify import check


def parse_frames(frames):
    lines = frames.splitlines()
    track = bool(lines and lines[0] == "TRACK_REJECTS 1")
    samples = []
    rejected = missing = prev = prev_time = 0
    for line in (lines[1:-1] if track else lines):
        bad = line.startswith("REJECT ")
        check(not bad or track, "unexpected rejection")
        seq, at, value = map(int, line.split()[1:] if bad else line.split())
        check(seq > prev and at > prev_time and value > 0, "invalid observation")
        missing += seq - prev - 1
        prev, prev_time = seq, at
        if bad:
            rejected += 1
        else:
            samples.append((seq, at, value))
    if track:
        check(lines[-1] == f"REJECTED {rejected}", "wrong rejection count")
    return samples, rejected, missing


def audit(log, frames):
    samples, _, _ = parse_frames(frames)
    last_seq = last_ms = 0
    times = []
    for seq, at, rgb in samples:
        check(seq > last_seq and at > last_ms and (not last_ms or at - last_ms <= 1000),
              "frame order or gap")
        check(0 < rgb <= 640 * 480 * 3 * 255, "invalid RGB sum")
        times.append(at)
        last_seq, last_ms = seq, at
    check(len(times) >= 24, "too few frames")

    lines = iter(log.splitlines())
    fixed = None
    last = 0

    def event(name, cycle):
        nonlocal fixed, last
        fields = next(lines, "").split()
        check(len(fields) == 10 and fields[:3] == ["DUAL", name, str(cycle)],
              f"expected {name} {cycle}")
        t, cb, cam, hb, hub, eb, esp = map(int, fields[3:])
        if fixed is None:
            fixed = cb, cam, hb, hub
        check(fixed == (cb, cam, hb, hub) and 0 < cb < 256 and 0 < hb < 256 and cb != hb
              and 1 < cam < 128 and 1 < hub < 128, "camera or hub topology")
        if name in ("REMOVED", "INSERT"):
            check(eb == esp == 0, "ESP still visible")
        else:
            check(eb == hb and 1 < esp < 128 and esp != hub, "ESP address")
        check(last <= t <= times[-1], "event outside stream")
        last = t
        return t, esp

    addr = None
    for i in range(4):
        if i:
            unplug, old = event("UNPLUG", i)
            removed, _ = event("REMOVED", i)
            insert, _ = event("INSERT", i)
            enum, new = event("ENUM", i)
            check(old == addr and new != old, "unexpected or stale ESP address")
            check(removed - unplug <= 20000 and enum - insert <= 20000, "enumeration timeout")
            check(insert - removed >= 1000, "ESP absence shorter than one second")
            check(any(removed < t < insert for t in times), "no frame while ESP absent")
            addr = new
        query, device = event("QUERY", i)
        if i == 0:
            addr = device
            check(times[11] <= query, "stream not ready")
        check(device == addr, "wrong CDC device")
        usb = []
        row = next(lines, "")
        while row.startswith("USB "):
            usb.append(row)
            row = next(lines, "")
        cb, cam, hb, hub = fixed
        for b, d, identity in [(cb, cam, "1e45:8022"), (hb, hub, "1a40:0101"),
                               (hb, device, "303a:1001")]:
            check([r for r in usb if r.endswith(identity)] ==
                  [f"USB /dev/bus/usb/{b:03}/{d:03} {identity}"], "usbfs mismatch")
        check(row == "CDC data=1 tx=01 rx=81", "CDC endpoints")
        check(next(lines, "") == "GET_STATUS TX aa 55 21 00 21", "GET_STATUS only")
        status = re.fullmatch(
            r"STATUS RX aa 55 91 07 00 00 00 00 00 00 00 96 xor=OK state=0 rpm0=0 rpm1=0 "
            r"distActive=0 result=0 start_ms=(\d+) elapsed_ms=(\d+)", next(lines, ""))
        check(status and next(lines, "") == "PASS ESP32 stationary GET_STATUS", "stationary reply")
        start, elapsed = map(int, status.groups())
        reply, device = event("REPLY", i)
        check(device == addr and query <= start <= start + elapsed <= reply and elapsed <= 1200,
              "CDC timing or address")
    check(last <= times[-12], "stream ended before final status")
    check(list(lines) == [f"DUAL_DONE {len(times)}"], "missing, mixed or truncated run")
    return len(times), max(t - s for s, t in zip(times, times[1:]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path)
    parser.add_argument("frames", type=Path)
    args = parser.parse_args()
    try:
        text = args.frames.read_text()
        count, gap = audit(args.events.read_text(), text)
        _, dropped, skipped = parse_frames(text)
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
    print(f"PASS frames={count} max_gap_ms={gap} reattachments=3 stationary_replies=4 "
          f"decode_rejects={dropped} sequence_gaps={skipped}")
