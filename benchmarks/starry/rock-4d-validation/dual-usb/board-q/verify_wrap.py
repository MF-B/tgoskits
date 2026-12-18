"""Check every independently opened GET_STATUS transaction offline."""
from pathlib import Path
import hashlib
import re
import sys


def verify(data):
    chunks = data.decode("utf-8").split("OPEN ")
    if chunks.pop(0) or len(chunks) != 260:
        raise ValueError("expected 260 independent opens")
    times = []
    for index, chunk in enumerate(chunks, 1):
        lines = chunk.splitlines()
        if (lines[0] != str(index) or lines[-1] != "PASS ESP32 stationary GET_STATUS"
                or sum(line.endswith(" 303a:1001") for line in lines) != 1
                or not all(line.startswith("USB ") for line in lines[1:-4])
                or lines[-4:-2] != ["CDC data=1 tx=01 rx=81", "GET_STATUS TX aa 55 21 00 21"]):
            raise ValueError(f"invalid topology or command at open {index}")
        reply = re.fullmatch(
            r"STATUS RX aa 55 91 07 00 00 00 00 00 00 00 96 xor=OK state=0 rpm0=0 rpm1=0 "
            r"distActive=0 result=0 start_ms=(\d+) elapsed_ms=(\d+)", lines[-2])
        if not reply:
            raise ValueError(f"missing stationary reply at open {index}")
        start, duration = map(int, reply.groups())
        if times and times[-1][0] + times[-1][1] > start:
            raise ValueError(f"overlapping transactions at open {index}")
        times.append((start, duration))
    durations = [t[1] for t in times]
    print(f"PASS opens={len(times)} elapsed_ms={min(durations)}..{max(durations)} "
          f"start_span_ms={times[-1][0] - times[0][0]} sha256={hashlib.sha256(data).hexdigest()}")


if __name__ == "__main__":
    try:
        verify(Path(sys.argv[1]).read_bytes())
    except (IndexError, OSError, ValueError) as exc:
        sys.exit(f"FAIL {exc}")
