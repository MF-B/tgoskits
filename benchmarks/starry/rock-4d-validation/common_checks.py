"""Shared host checks for ROCK 4D regression evidence.

Task-specific verifiers keep their original numeric thresholds and probe
formats; only the measurement, ordering and result primitives are shared.
"""
import re


KERNEL_TIMESTAMP = re.compile(r"^\s*\[\s*(\d+)\.(\d+)\s")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def window_ns(start_ns, end_ns, minimum_ns, reason):
    """Return one measured window after enforcing its acceptance floor."""
    require(start_ns <= end_ns, f"{reason}: reversed window")
    duration = end_ns - start_ns
    require(duration >= minimum_ns, reason)
    return duration


def shared_window_ns(starts, ends):
    """Intersect measured process windows without trusting warmup samples."""
    require(len(starts) == len(ends) and starts, "shared window: no process windows")
    require(all(a <= b for a, b in zip(starts, ends)), "shared window: reversed process window")
    return max(0, min(ends) - max(starts))


def ordered_kernel_events(lines):
    """Parse printk timestamps and order kernel events independently of UART."""
    measured = []
    for line in lines:
        ns = kernel_timestamp_ns(line)
        measured.append((ns, line.strip()))
    return sorted(measured, key=lambda item: item[0])


def kernel_timestamp_ns(line):
    stamp = KERNEL_TIMESTAMP.match(line)
    require(stamp, f"missing kernel timestamp: {line.strip()}")
    return int(stamp.group(1)) * 1_000_000_000 + int(stamp.group(2).ljust(9, "0")[:9])


def successful_exit(returncode, reason):
    require(isinstance(returncode, int) and returncode == 0, reason)
    return returncode
