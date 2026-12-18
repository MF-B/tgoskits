"""Check paired UVC runs and the status query stream offline."""
import argparse
from collections import Counter
import hashlib
from pathlib import Path, PurePosixPath
import re
import sys
import tarfile

ROOT = Path(__file__).resolve().parent


def require(cond, why):
    if not cond:
        raise ValueError(why)


def get_logs(archive):
    if archive.is_dir():
        return {p.relative_to(archive).as_posix(): p.read_text(encoding="utf-8")
                for p in archive.glob("**/*") if p.is_file() and not p.is_symlink()}
    logs, roots = {}, set()
    with tarfile.open(archive, "r:gz") as tf:
        for item in tf:
            if item.isdir():
                continue
            parts = PurePosixPath(item.name).parts
            require(item.isfile() and item.size <= 32 * 1024**2 and 2 <= len(parts) <= 3
                    and '..' not in parts, "unexpected archive entry")
            roots.add(parts[0])
            path = '/'.join(parts[1:])
            require(path not in logs, "duplicate log")
            logs[path] = tf.extractfile(item).read().decode('utf-8').replace("\r\n", "\n")
    require(len(roots) == 1, "mixed trials")
    return logs


def topology(log):
    matches = re.findall(r"^FOUND (\w+) (\w+:\w+) /dev/bus/usb/(\d+)/(\d+) node=1$", log, re.M)
    require([m[:3] for m in matches] ==
            [("camera", "1e45:8022", "001"), ("hub", "1a40:0101", "002"),
             ("esp", "303a:1001", "002")], "unexpected port or identity")
    require("PATH_BUS separate-from-hub" in log, "same bus")
    return matches


def control(lines, fps):
    ctrl = [s.split() for s in lines if s.startswith("CTRL ")]
    require([s[1] for s in ctrl] == ["PROBE_SET", "PROBE_GET", "COMMIT_SET"],
            "failed mode negotiation")
    iface, fmt, frame, dt = map(int, ctrl[0][2:6])
    require(all(x[2:6] == ctrl[0][2:6] and len(x) == 8 and x[6] == x[7]
                and int(x[6]) >= 26 for x in ctrl) and abs(dt * fps - 10**7) <= fps,
            "interval or transfer mismatch")
    supported = f"MODE {fmt} {frame} {dt}" in lines
    for line in lines:
        if line.startswith(f"RANGE {fmt} {frame} "):
            lo, hi, step = map(int, line.split()[3:])
            supported |= lo <= dt <= hi and (dt == lo or step and not (dt - lo) % step)
    require(supported, "interval not advertised")
    return dt


def check_cdc(lines, mode, start, end, ids, queries):
    if mode == "solo":
        require(not lines and not queries, "unexpected CDC activity in solo")
        return
    spans = []
    k, prev = 0, start

    def take():
        nonlocal k
        require(k < len(lines), "missing status evidence")
        k += 1
        return lines[k - 1]

    for idx in range(1, queries + 1):
        query = take().split()
        require(len(query) == 3 and query[:2] == ["QUERY", str(idx)], "query number")
        t = int(query[2])
        spans.append(t - prev)
        prev = t
        usb = []
        while k < len(lines) and lines[k].startswith("USB "):
            usb.append(take())
        for _, dev, bus, addr in ids:
            require([r for r in usb if r.endswith(dev)] ==
                    [f"USB /dev/bus/usb/{bus}/{addr} {dev}"], "CDC topology")
        require(take() == "CDC data=1 tx=01 rx=81" and take() == "GET_STATUS TX aa 55 21 00 21",
                "wrong command")
        m = re.fullmatch(
            r"STATUS RX aa 55 91 07 00 00 00 00 00 00 00 96 xor=OK state=0 rpm0=0 rpm1=0 "
            r"distActive=0 result=0 start_ms=(\d+) elapsed_ms=(\d+)", take())
        require(m and take() == "PASS ESP32 stationary GET_STATUS", "invalid status")
        began, elapsed = map(int, m.groups())
        reply = take().split()
        require(len(reply) == 4 and reply[:2] == ["REPLY", str(idx)] and reply[-1] == '0'
                and t <= began <= began + elapsed <= int(reply[2]) and elapsed <= 1200,
                "CDC reply or duration")
    require(k == len(lines) and queries and min(spans) >= 250 and max(spans) <= 500
            and 0 <= end - prev <= 500, "incomplete queries or cadence")
    print(f"  GET_STATUS={queries} period_ms={min(spans)}..{max(spans)}")


def check_order(text, transfers):
    entries = text.splitlines()
    head = entries[0].split()
    require(head[0] == "ORDER_STATS", "missing order statistics")
    submitted, complete, changes, overlap, lost = map(int, head[1:])
    require(not lost and not changes and not overlap and complete == transfers and submitted >= complete
            and len(entries) == 1, "missing or nonsequential transfer observations")
    print(f"  order submitted={submitted} callbacks={complete} jumps={changes} "
          f"overlapping_submits={overlap}")


def inspect(logs, mode, fps):
    def read(name):
        return logs[f"{mode}/{name}"]
    ids = topology(read("before.txt"))
    require(ids == topology(read("after.txt")), "USB topology changed")
    lines = read("events.txt").splitlines()
    require(lines[0] == f"TEST {mode} {fps} 640 480 900", "wrong mode")
    require(lines[1] == f"CAM 1 {int(ids[0][-1])} 1e45:8022", "wrong camera")
    errors = read("errors.txt").splitlines()
    if errors:
        print(f"  {mode} errors:", dict(Counter(s.split()[0] for s in errors if s)))
        raw = [s.split() for s in errors if s.startswith("RAW_ISO ")]
        if raw:
            print("  RAW_ISO packet errno:", dict(Counter(int(s[5]) for s in raw)))
        for line in errors[:3]:
            print(" ", line[:180])
    dt = control(lines, fps)
    stream = next(i for i, row in enumerate(lines) if row.startswith("STREAM "))
    parts = lines[stream].split()
    require(len(parts) == 10 and int(parts[2]) == dt, "no matching stream")
    began = int(parts[1])
    require(parts[5:7] == ["iso", "81"] and min(map(int, parts[7:])) > 0, "wrong endpoint")
    require(lines[-3].startswith("RAW_STATS ") and lines[-2].startswith("USB_STATS ")
            and lines[-1].startswith("SUMMARY "), "incomplete trial")
    raw_urbs, raw_bad = map(int, lines[-3].split()[1:])
    transfers, packets, empty, xfer, pkt, header, errbit = map(int, lines[-2].split()[1:])
    seen, ok, bad, nseq, late, gap, vgap, duration, ncdc, code = map(int, lines[-1].split()[1:])
    frames = [tuple(map(int, s.split())) for s in read("frames.txt").splitlines()]
    require(len(frames) == seen and seen > 0, "missing frame log")
    valid, excluded, all_times = [], [], []
    discontinuities = slow = prev = 0
    previous_stats = (0, 0, 0, 0)
    for i, row in enumerate(frames, 1):
        number, seq, t, size, good, rgb, *stats = row
        require(i == number and (not all_times or t > all_times[-1]) and t >= began,
                "observation order")
        require(len(stats) == 4 and all(a <= b for a, b in zip(previous_stats, stats)),
                "decreasing error counters")
        previous_stats = stats
        all_times.append(t)
        discontinuities += seq != prev + 1
        prev = seq
        slow += t - (valid[-1] if valid else began) > 1000
        if good == 1:
            require(size > 3 and 0 <= rgb <= 640 * 480 * 3 * 255, "invalid decoded payload")
            valid.append(t)
        else:
            require(good == 0 and rgb == 0, "invalid rejection")
            excluded.append(seq)
    max_gap = lambda xs: max((b - a for a, b in zip(xs, xs[1:])), default=0)
    require([ok, bad, nseq, late, gap, vgap, duration] ==
            [len(valid), len(excluded), discontinuities, slow,
             max_gap(all_times), max_gap(valid), all_times[-1] - all_times[0]],
            "frame log vs. summary")
    require(all(a <= b for a, b in zip(previous_stats, [xfer, pkt, header, errbit])),
            "terminal counters")
    hz = (seen - 1) * 1000 / duration if duration else 0
    print(f"  {mode} dt_100ns={dt} observed_fps={hz:.3f} alt={parts[7]} B_per_packet={parts[8]} "
          f"valid={ok}/{seen} rejected={bad} discontinuities={nseq} "
          f"gap_ms={gap} valid_gap_ms={vgap} raw_err={raw_bad} packets={packets} empty={empty}")
    if excluded:
        print("  rejected_seq", excluded[:30])
    check_order(read("order.txt"), transfers)
    check_cdc(lines[stream + 1:-3], mode, began, all_times[-1], ids, ncdc)
    require(not code and not int(read("exit.code")) and not errors and ok == seen == 900
            and not any([bad, nseq, late, xfer, pkt, header, errbit, raw_bad]) and
            raw_urbs == transfers > 0 and packets == transfers * 128 and packets > empty >= 0, "strict trial failed")
    require(round(hz) == fps, "observed cadence does not round to negotiated fps")
    return ids, parts[2:]


def verify(logs, fps, expected):
    require(logs["tools.sha256"] == expected, "tool SHA mismatch")
    good = []
    for mode in ("solo", "cdc"):
        try:
            good.append(inspect(logs, mode, fps))
        except (ValueError, StopIteration, KeyError, IndexError) as exc:
            print(f"  FAIL {mode}: {exc}")
    require(len(good) == 2 and good[0] == good[1] and not int(logs["result.code"]),
            "pair incomplete, failed, or mode/topology changed")
    print(f"PASS pair 640x480 nominal={fps} fps" +
          (" (optional low-rate diagnostic only)" if fps < 30 else ""))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("archive", type=Path)
    p.add_argument("--fps", type=int, default=30, choices=[30, 15, 10])
    p.add_argument("--sha256")
    p.add_argument("--manifest", type=Path, default=ROOT / "manifest.sha256")
    args = p.parse_args()
    try:
        if args.sha256:
            require(hashlib.sha256(args.archive.read_bytes()).hexdigest() == args.sha256.lower(),
                    "archive checksum")
        data = get_logs(args.archive)
        verify(data, args.fps, args.manifest.read_text())
    except (ValueError, OSError, KeyError, IndexError, tarfile.TarError) as e:
        sys.exit(f"FAIL {e}")
