"""Audit board trials and replay the published kernel events."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from common_checks import kernel_timestamp_ns, ordered_kernel_events
from verify import HIGH, LOW, ROOT, check, check_model, compare, point, workload


def transitions(paths, *, with_placement=False, manifest=None):
    """Keep only measured load decisions and the actual writes and readbacks."""
    lines = []
    events = []
    for path in paths:
        text = path.read_text(encoding="utf-8", errors="replace")
        lines.extend(re.sub(r"\x1b\[[0-9;]*m", "", text).splitlines())
    if manifest is None:
        measured = [line for line in lines
                    if "rknpu load " in line or "rknpu opp " in line]
        events = [line for _, line in ordered_kernel_events(measured)]
    else:
        run = manifest["run"]
        boot_marker = run["boot_marker"]
        boot_positions = [index for index, line in enumerate(lines)
                          if line.strip() == boot_marker]
        check(len(boot_positions) == 1, f"boot marker count {len(boot_positions)}")
        previous = boot_positions[0]
        check(not any("rknpu load " in line or "rknpu opp " in line
                      for line in lines[:previous]), "transition before boot marker")
        measured = []
        previous_end = -1
        for stage in run["stages"]:
            matches = [index for index, line in enumerate(lines)
                       if line.strip() == stage["done_marker"]]
            check(len(matches) == 1, f"stage marker count {stage['name']} {len(matches)}")
            index = matches[0]
            check(index > previous, f"stage marker out of order {stage['name']}")
            records = [line for line in lines[previous + 1:index]
                       if "rknpu load " in line or "rknpu opp " in line]
            check(len(records) == stage["transition_count"] * 5,
                  f"stage transition count {stage['name']}")
            stamps = [kernel_timestamp_ns(line) for line in records]
            check(stage["kernel_start_ns"] <= min(stamps) and max(stamps) <= stage["kernel_end_ns"],
                  f"transition outside stage time range {stage['name']}")
            check(min(stamps) == stage["kernel_start_ns"]
                  and max(stamps) == stage["kernel_end_ns"],
                  f"stage time range does not match capture {stage['name']}")
            check(stage["kernel_start_ns"] >= previous_end,
                  f"stage time range out of order {stage['name']}")
            print(f"stage {stage['name']} exit_code={stage['exit_code']} "
                  f"kernel_ns=[{stage['kernel_start_ns']},{stage['kernel_end_ns']}] "
                  f"transitions={stage['transition_count']}")
            measured.extend(records)
            previous = index
            previous_end = stage["kernel_end_ns"]
        check(not any("rknpu load " in line or "rknpu opp " in line
                      for line in lines[previous + 1:]), "transition after last stage marker")
        # UART arrival order is not evidence; sort the combined files globally
        # by kernel time so splitting a swap across two console files cannot
        # hide it.
        events = [line for _, line in ordered_kernel_events(measured)]
    up = ["write rail uv=800000 selector=48", "readback hz=700000000 uv=800000",
          "write clock hz=800000000", "readback hz=800000000 uv=800000"]
    down = ["write clock hz=700000000", "readback hz=700000000 uv=800000",
            "write rail uv=775000 selector=44", "readback hz=700000000 uv=775000"]
    check(len(events) in ((75,) if with_placement else (55, 75)), "incomplete transition history")
    last = -1
    for i in range(0, len(events), 5):
        match = re.search(r"rknpu load t_ns=(\d+) core_busy_ns=\[(\d+), (\d+)\] "
                          r"window_ns=(\d+) target_hz=(\d+)$", events[i])
        check(match, events[i])
        now, a, b, window, hz = map(int, match.groups())
        check(now > last and 100_000_000 <= window and max(a, b) <= window, events[i])
        last = now
        if i % 10:
            check(hz == 800_000_000 and 10 * max(a, b) >= window, events[i])
            expected = up
        else:
            check(hz == 700_000_000 and a == b == 0, events[i])
            expected = down
        check([s.partition("rknpu opp ")[2] for s in events[i+1:i+5]] == expected,
              f"unsafe or incomplete transition at {now}")
    return events


def frames(root, tag, model, count, mode, mask=None):
    """Check each model output, copy-back count, selected mask and driver failures."""
    default, size = (1, 3588000) if model == "A" else (2, 2002)
    if mask is None:
        mask = default
    lines, warmup, rows = workload(root, tag, size)
    meta, = [s for s in lines if s.startswith("META ")]
    fields = meta.split()
    check(len(fields) == 7 and fields[1] == tag and fields[3:5] == [model, str(mask)]
          and fields[6] == mode, tag)
    n = len(rows)
    if mode == "soak":
        # compare.sh collects a margin above the 60-second acceptance floor;
        # verify.py already enforces the actual measured duration.
        check(int(fields[5]) >= 60, f"{tag} short soak request")
    else:
        check(fields[5] == str(count) and n == count, f"{tag} incomplete replay")
    begin, end = [line for line in lines if line.startswith(("STATS begin ", "STATS end "))]
    check(begin.startswith("STATS begin ") and end.startswith("STATS end "), tag)
    first = list(map(int, begin.split()[2:]))
    last = list(map(int, end.split()[2:]))
    jobs = sum(row[7] for row in rows)
    check(len(first) == len(last) == 29 and last[11] == mask, f"{tag} monitor mask")
    check(all(last[i] - first[i] == jobs for i in (4, 10, 16, 17, 28)), f"{tag} submits")
    check(not any(last[i] for i in (1, 3, 5, 7, 9, 14, 15, 18, 19, 20, 21, 22)), f"{tag} errors")
    start, stop = rows[0][1], rows[-1][4]
    p95 = sorted(r[4] - r[1] for r in rows)[(95 * n - 1) // 100]
    print(meta, begin, end, lines[-1], sep="\n")
    print(f"{tag} first_ns={start} last_ns={stop} submits={jobs} "
          f"fps={n*1e9/(stop-start):.3f} p95_ms={p95/1e6:.3f}")
    print(hashlib.sha256((root / (tag + ".log")).read_bytes()).hexdigest(), tag + ".log")
    return warmup, start, stop, rows


def cycle(root, i, previous):
    idle = point(root, f"idle{i}", LOW)
    active = point(root, f"active{i}", HIGH)
    final = point(root, f"final{i}", LOW)
    warmup, start, stop, _ = frames(root, f"single{i}", "A", 60, "run")
    check(previous < idle <= warmup and start <= active <= stop < final,
          f"cycle {i} sample timing")
    return final


def load_window(left, right, mask):
    """Count only complete frames inside both measurement intervals."""
    start = max(left[0][1], right[0][1])
    end = min(left[-1][4], right[-1][4])
    check(end > start, "no shared measurement interval")
    busy = [0, 0]
    for records, core in ((left, 0), (right, mask - 1)):
        elapsed = sum(row[8] for row in records if start <= row[1] and row[4] <= end)
        check(elapsed > 0, "missing device timings")
        busy[core] += elapsed
    check(max(busy) * 1000 <= end - start, "impossible per-core duration")
    return start, end, busy


def placements(root, last=-1):
    """Check task7 same/split runs using only the measured frames."""
    check((root / "complete").read_text().strip() == "completed same and split workloads",
          "incomplete placement run")
    check_model(root)
    for name, mask in (("same", 1), ("split", 2)):
        before = point(root, name + "-before", LOW)
        active = point(root, name + "-active", HIGH)
        after = point(root, name + "-after", LOW)
        warm_a, a, b, left = frames(root, name + "a", "A", 40, "run", 1)
        warm_b, c, d, right = frames(root, name + "b", "B", 800, "run", mask)
        check(last < before <= min(warm_a, warm_b) and max(a, c) <= active <= min(b, d)
              and max(b, d) < after, f"{name} readback outside measurement")
        start, stop, busy = load_window(left, right, mask)
        # hw_elapse_time includes polling. Only complete frames contribute to this bound.
        overlap = max(0, sum(busy) * 1000 - (stop - start))
        print(f"{name} matched=840/840 start_ns={start} end_ns={stop} "
              f"elapsed_us={busy} min_overlap_ns={overlap}")
        last = after


def audit(root, repeat):
    inputs = (root / "inputs.sha256").read_bytes()
    check(inputs == (repeat / "inputs.sha256").read_bytes(), "different inputs or references")
    for line in inputs.decode().splitlines():
        digest, name = line.split(maxsplit=1)
        print(digest, Path(name).name)
    print((root / "guard.log").read_text().strip())
    # Reference generation has its own END status.  These logs were previously
    # written but never audited, so a failed reference run could be sealed as a
    # successful trial.
    workload(root, "refa", 3588000)
    workload(root, "refb", 2002)
    previous = compare(root)
    for phase in ("fixed", "dynamic"):
        for model in ("A", "B"):
            frames(root, phase + model.lower(), model, 60, "soak")
    frames(root, "recovery", "A", 30, "run")
    for i in range(1, 4):
        previous = cycle(repeat, i, previous)
    print("PASS three single-core cycles with matching reference and in-run readback")
    return previous


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path, nargs="?", help="directory with raw comparison files")
    parser.add_argument("--repeat", type=Path, help="separate directory for cycle.sh files")
    parser.add_argument("--placement", type=Path, help="task7 same/split logs and OPP samples")
    parser.add_argument("--console", type=Path, nargs="+", help="ordered console logs for both phases")
    parser.add_argument("--manifest", type=Path, help="sealed manifest with boot/stage bounds")
    args = parser.parse_args()
    manifest = None
    if args.manifest:
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
    previous = -1
    if args.trial:
        previous = audit(args.trial, args.repeat or args.trial)
    if args.placement:
        if args.trial:
            check((args.trial / "inputs.sha256").read_bytes() ==
                  (args.placement / "inputs.sha256").read_bytes(), "different placement inputs")
        placements(args.placement, previous)
    if args.console or not (args.trial or args.placement):
        records = transitions(args.console or [ROOT / "board-a" / "transitions.txt"],
                              with_placement=bool(args.placement) or not args.console,
                              manifest=manifest)
        print("\n".join(records))
        print(f"PASS {len(records)//5} ordered transitions")
