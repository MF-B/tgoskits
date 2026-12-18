"""Audit the historical CSV or a new task6 capture log, entirely offline."""
import argparse
import csv
import re
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent
PIXELS = 640 * 480
PHASES = {
    "reopen": ("open1", "open2", "burst1", "burst2"),
    "plug": ("plug", "plug_ref"),
    "fast": ("fast1", "fast2", "fast2_ref"),
    "live": ("live", "recover", "recover_ref"),
    "manual": ("manual1", "manual2", "manual2_ref"),
}
ROUNDS = ("base",) + tuple(name for k, group in PHASES.items() if k != "manual" for name in group)
MANUAL = {"manual1", "manual2"}
PLUGS = {"plug", "fast1", "fast2", "recover"} | MANUAL
OPERATOR_MS = 120000
# Use the exact bound compiled into the collector.
FAST_GAP_LIMIT_MS = int(re.search(
    r"^#define FAST_GAP_LIMIT_MS ([1-9][0-9]*)$",
    (ROOT / "timing.h").read_text(encoding="ascii"), re.M)[1])


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def table(path):
    return list(csv.DictReader(read(path).splitlines()))


def check(condition, name):
    if not condition:
        raise ValueError(name)


def hotplug():
    samples = table("first-frames.csv")
    check([r["usb"] for r in samples] == ["002", "002", "002", "003", "004"], "USB order")
    for key in ("pid", "sha256"):
        check(len({r[key] for r in samples}) == 5, key)
    check(all(float(r["changed_percent"]) > 10 for r in samples[1:]), "reported scene changes")
    check([r["sample"] for r in samples] == ["new", "open1", "open2", "hotfix1", "hotfix2"], "order")
    for r in samples[1:]:
        check(0 < int(r["stream_ms"]) <= int(r["process_ms"]) <= 249, "timing")
    print("PASS historical CSV only: two reopens and two camera reattachments")


def compare(red, control):
    """Classify changes in red share (percentage points), not their cause."""
    reference = median(control[-3:])
    if max(control) - min(control) > 2:
        return "unstable control"
    if red[0] - reference < 5:
        return "no initial red excess"
    if all(abs(value - reference) <= 2 for value in red[-3:]):
        return "settled within stream"
    if all(value - reference >= 5 for value in red[-3:]):
        return "red excess still present at end of stream"
    return "inconclusive"


def capture_events(lines):
    return [s for s in map(str.strip, lines) if s.startswith(
        ("PHASE", "RUN ", "REMOVE ", "MANUAL ", "ENUM ", "EXIT ", "LIVE_CHECK", "ROUND ", "RGB ", "TASK6_"))]


def audit_capture(lines, timings=None):
    """Accept one invocation, either the complete run or one named phase."""
    events = capture_events(lines)
    phase = None
    rounds = ROUNDS
    if events and events[0].startswith("PHASE"):
        marker, _, phase = events.pop(0).partition(" ")
        check(marker == "PHASE" and phase in PHASES, "unknown phase")
        rounds = ("base",) + PHASES[phase]
    # Earlier archived logs may omit the RUN diagnostics entirely.
    has_run = any(row.startswith("RUN ") for row in events)
    check(phase != "manual" or has_run, "manual: missing address history")
    rows = iter(events)
    colors, fast_gap = check_rounds(rows, rounds, phase, timings, has_run=has_run)
    end = "TASK6_PHASE_OK" if phase else "TASK6_CAPTURE_OK"
    tail = list(rows)
    if fast_gap > FAST_GAP_LIMIT_MS:
        # Older captures used the normal terminator even on a late replug.
        check(tail in ([end], [f"TASK6_ORDINARY_RECONNECT gap_ms={fast_gap}"]),
              "incomplete or mixed runs")
        raise ValueError(f"ordinary reconnect only: gap_ms={fast_gap} exceeds {FAST_GAP_LIMIT_MS}")
    check(tail == [end], "incomplete or mixed runs")
    return phase, colors


def check_rounds(rows, rounds, phase, timings=None, *, has_run=True):
    """Consume individual rounds. The caller must verify the remaining events."""
    colors = {}
    old = bus = 0
    pids = set()
    fast_gap = -1
    prior_capture = 0
    for name in rounds:
        if has_run:
            check(next(rows, "") == f"RUN {name} bus={bus} old={old}", f"{name}: previous address")
        plug = name in PLUGS
        manual = name in MANUAL
        if manual:
            timing = re.fullmatch(
                rf"MANUAL {name} prompt_to_remove_ms=(\d+) close_to_remove_ms=(\d+)", next(rows, ""))
            check(timing, f"{name}: missing removal timing")
            removal, since_close = map(int, timing.groups())
            check(removal <= OPERATOR_MS and removal <= since_close, f"{name}: removal timing")
        if plug:
            check(next(rows, "") == f"REMOVE {name} old={old} stale=0", f"{name}: old node")
            enum_row = next(rows, "")
        exit_row = next(rows, "")
        row = next(rows, "")
        if name == "live" and (phase == "live" or row.startswith("LIVE_CHECK")):
            timing = re.fullmatch(r"LIVE_CHECK gap_ms=([0-9]+)", row)
            check(timing and int(timing[1]) <= 500, "live: last frame at disconnect")
            row = next(rows, "")
        fields = row.split()
        check(fields[:2] == ["ROUND", name] and len(fields) == 11, f"expected {name}")
        b, addr, pid, n, enum, first, opened, gap, stopped = map(int, fields[2:])
        check(0 < b < 256 and 1 < addr < 128 and (not bus or b == bus), f"{name}: address")
        check(pid > 0 and pid not in pids and opened > 0, f"{name}: PID or timing")
        pids.add(pid)
        check(exit_row == f"EXIT {name} pid={pid} status=0 exit_ms={stopped}", f"{name}: exit")
        check(0 <= stopped <= 5000 and n >= 12 if name == "live" else stopped == -1 and n == 12,
              f"{name}: stream exit or count")
        if name == "manual2":
            check(gap >= prior_capture + since_close + enum, "manual2: impossible enumeration interval")
        elif name == "fast2":
            check(gap > 0 and gap >= prior_capture + enum, "fast2: impossible enumeration interval")
            fast_gap = gap
        else:
            check(gap == -1, f"{name}: unexpected enumeration interval")
        if plug:
            window = OPERATOR_MS if manual else 15000
            check(addr != old and 0 <= enum <= window and first >= opened, f"{name}: recovery")
            check(enum_row == f"ENUM {name} bus={b} device={addr} old={old} stale=0 "
                  f"enum_ms={enum} gap_ms={gap}", f"{name}: enumeration or stale node")
        else:
            check((not old or addr == old) and enum == first == -1, f"{name}: unexpected replug")
        bus, old = b, addr
        colors[name] = []
        last_t = -1
        for i in range(12):
            fields = next(rows, "").split()
            check(fields[:2] == ["RGB", name] and len(fields) == 8, f"{name}: missing frame")
            seq, t, r, g, b_sum, changed = map(int, fields[2:])
            check(seq == i + 1 and t > last_t and (i or t == 0), f"{name}: frame order")
            last_t = t
            check(0 <= min(r, g, b_sum) and max(r, g, b_sum) <= 255 * PIXELS
                  and r + g + b_sum > 0 and 0 <= changed <= PIXELS, f"{name}: pixel values")
            if ((plug and not manual) or name in ("open1", "open2")) and i in (0, 11):
                check(changed > PIXELS // 10, f"{name}: scene did not change")
            colors[name].append(100 * r / (r + g + b_sum))
        if name in ("manual1", "fast1"):
            prior_capture = first + last_t
        if manual:
            if timings is not None:
                timings.append((name, removal, since_close, enum, first, gap))
    return colors, fast_gap


def audit(lines):
    return audit_capture(lines)[1]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", type=Path)
    args = parser.parse_args()
    try:
        if args.log:
            timings = []
            phase, colors = audit_capture(args.log.read_text(encoding="utf-8").splitlines(), timings)
            for name, removal, since_close, enum, first, gap in timings:
                print(f"{name} prompt_to_remove_ms={removal} close_to_remove_ms={since_close} "
                      f"prompt_to_enum_ms={enum} enum_to_first_ms={first}")
                if name == "manual2":
                    print(f"manual interval_ms={gap}")
            for name, values in colors.items():
                print(name, "R/(R+G+B) %", " ".join(f"{value:.2f}" for value in values))
                if name.endswith("_ref"):
                    print(name[:-4], compare(colors[name[:-4]], values))
            if phase:
                print(f"PASS {phase} phase only")
            else:
                print("PASS capture lifecycle and scene changes, inspect color comparisons above")
        else:
            hotplug()
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
