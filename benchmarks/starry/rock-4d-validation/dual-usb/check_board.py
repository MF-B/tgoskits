"""Cross-check the recorded trial against its serial excerpts, offline."""
import hashlib
from pathlib import Path
import re

from audit import audit, parse_frames
from verify import check


def verify_board(folder):
    usb = (folder / "usb.txt").read_text(encoding="ascii")
    trace = usb.split("[concurrent, serial]\n", 1)[1]
    events = (folder / "events.txt").read_text(encoding="ascii")
    frames = (folder / "frames.txt").read_text(encoding="ascii")
    for name, data in (("events", events), ("frames", frames)):
        digest = hashlib.sha256(data.encode("ascii")).hexdigest()
        check(f"{digest}  {name}.log" in trace.splitlines(), f"{name} digest")

    count, gap = audit(events, frames)
    samples, rejects, missing = parse_frames(frames)
    check((count, gap, rejects, missing) == (965, 68, 5, 0), "unexpected sample totals")
    check("xHCI slot 1: 1a40:0101 High" in usb, "missing upstream hub")
    check(re.search(r"^RUN_EXIT dual-\S+ 0$", trace, re.M) and "\nR6_END_0\n" in trace,
          "missing successful exit")
    check([s for s in trace.splitlines() if s.startswith("DUAL")] ==
          [s for s in events.splitlines() if s.startswith("DUAL")], "serial vs. events")

    times = [t for _, t, _ in samples]
    print("round removed_to_insert_ms valid_while_absent insert_to_enum_ms next_frame_ms")
    for i in range(1, 4):
        # Confirm that each observed USB address is tied to an actual re-enumeration.
        changes = trace.split(f"DUAL UNPLUG {i} ", 1)[1].split(f"DUAL ENUM {i} ", 1)[0]
        for token in ("Port 1 connection changed: false", f"DUAL REMOVED {i} ",
                      f"DUAL INSERT {i} ", "Port 1 connection changed: true",
                      "Port 1 reset complete", "Port 1 device ready: speed=Full, enabled=true",
                      "Setting parent_port_number (TT): 1, parent_hub_slot_id: 1",
                      "xHCI slot 3: 303a:1001 Full"):
            _, found, changes = changes.partition(token)
            check(found, f"cycle {i}, missing or reordered {token}")
        removed, insert, enum = [
            int(row.split()[3]) for row in events.splitlines()
            if row.startswith((f"DUAL REMOVED {i} ", f"DUAL INSERT {i} ", f"DUAL ENUM {i} "))
        ]
        absent = sum(removed < t < insert for t in times)
        after = next(t for t in times if t >= enum)
        print(i, insert - removed, absent, enum - insert, after - enum)
    print(f"PASS recorded trial: valid={count} rejects={rejects} max_gap_ms={gap} "
          f"sequence_gaps={missing} elapsed_ms={times[-1] - times[0]}")


if __name__ == "__main__":
    verify_board(Path(__file__).resolve().parent / "board-b")
