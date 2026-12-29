#!/usr/bin/env python3
"""Bind task8 transition checks to one captured boot and its stage windows.

Run this once against the original ordered console captures and keep the
resulting JSON as the run record.  Re-sealing evidence must reuse this record;
do not regenerate it from modified logs when checking a suspected bad archive.
"""
import argparse
import json
from pathlib import Path
import re
import sys


sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from common_checks import ordered_kernel_events


ANSI = re.compile(r"\x1b\[[0-9;]*m")
TIMESTAMP = re.compile(r"^\s*\[\s*(\d+)\.(\d+)\s")


def timestamp_ns(line):
    match = TIMESTAMP.match(line)
    if not match:
        raise ValueError(f"missing kernel timestamp: {line.strip()}")
    return int(match.group(1)) * 1_000_000_000 + int(match.group(2).ljust(9, "0")[:9])


def transition_line(line):
    return "rknpu load " in line or "rknpu opp " in line


def make_record(paths, boot_marker, stage_specs):
    lines = []
    for path in paths:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
        lines.extend(ANSI.sub("", line) for line in text.splitlines())
    starts = [index for index, line in enumerate(lines) if line.strip() == boot_marker]
    if len(starts) != 1:
        raise ValueError(f"boot marker must occur exactly once: {starts}")
    if any(transition_line(line) for line in lines[:starts[0]]):
        raise ValueError("transition records appear before the boot marker")

    previous = starts[0]
    stages = []
    for name, marker_prefix in stage_specs:
        matches = [(index, line.strip()) for index, line in enumerate(lines)
                   if line.strip().startswith(marker_prefix)]
        if len(matches) != 1:
            raise ValueError(f"stage {name} marker must occur exactly once: {len(matches)}")
        index, marker = matches[0]
        if index <= previous:
            raise ValueError(f"stage {name} marker is out of order")
        raw_exit = marker[len(marker_prefix):]
        if not raw_exit.isdigit():
            raise ValueError(f"stage {name} has no numeric exit code: {marker}")
        records = [line for line in lines[previous + 1:index] if transition_line(line)]
        if not records or len(records) % 5:
            raise ValueError(f"stage {name} has an incomplete transition history")
        ordered = ordered_kernel_events(records)
        stamps = [stamp for stamp, _ in ordered]
        stages.append({
            "name": name,
            "exit_code": int(raw_exit),
            "done_marker": marker,
            "kernel_start_ns": min(stamps),
            "kernel_end_ns": max(stamps),
            "transition_count": len(records) // 5,
        })
        previous = index
    if any(transition_line(line) for line in lines[previous + 1:]):
        raise ValueError("transition records appear after the last stage marker")
    return {"boot_marker": boot_marker, "stages": stages}


def parser():
    result = argparse.ArgumentParser(description=__doc__)
    result.add_argument("console", type=Path, nargs="+")
    result.add_argument("--boot-marker", required=True)
    result.add_argument("--stage", action="append", default=[], metavar="NAME=PREFIX")
    result.add_argument("--output", type=Path, required=True)
    return result


if __name__ == "__main__":
    args = parser().parse_args()
    try:
        specs = []
        for value in args.stage:
            name, separator, prefix = value.partition("=")
            if not separator or not name or not prefix:
                raise ValueError(f"invalid --stage value: {value}")
            specs.append((name, prefix + "=" if not prefix.endswith("=") else prefix))
        record = make_record(args.console, args.boot_marker, specs)
        args.output.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"PASS wrote {args.output} with {len(record['stages'])} stage windows")
    except (OSError, ValueError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
