"""Local contract tests with synthetic JPEGs and serial events, no USB access."""
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import verify


EXPECTED = {
    "reopen": ("base", "open1", "open2", "burst1", "burst2"),
    "plug": ("base", "plug", "plug_ref"),
    "fast": ("base", "fast1", "fast2", "fast2_ref"),
    "live": ("base", "live", "recover", "recover_ref"),
    "manual": ("base", "manual1", "manual2", "manual2_ref"),
}

AARCH64_CC = os.environ.get("AARCH64_CC", "aarch64-linux-gnu-gcc")


def events(phase=None, *, modern=False):
    """One invocation, including a fresh base on each independent phase."""
    if phase:
        yield f"PHASE {phase}"
    addr = 2
    for pid, name in enumerate(EXPECTED[phase] if phase else verify.ROUNDS, 101):
        if phase or modern:
            yield ("RUN base bus=0 old=0" if name == "base" else f"RUN {name} bus=1 old={addr}")
        gap = 1900 if name == "fast2" else -1
        if name == "manual2":
            gap = 6750
        stop = 300 if name == "live" else -1
        enum = first = -1
        if name in ("manual1", "manual2"):
            yield f"MANUAL {name} prompt_to_remove_ms=500 close_to_remove_ms=550"
        if name in verify.PLUGS:
            yield f"REMOVE {name} old={addr} stale=0"
            addr += 1
            enum, first = 700, 280
            yield f"ENUM {name} bus=1 device={addr} old={addr-1} stale=0 enum_ms=700 gap_ms={gap}"
        yield f"EXIT {name} pid={pid} status=0 exit_ms={stop}"
        if (phase == "live" or modern) and name == "live":
            yield "LIVE_CHECK gap_ms=500"
        yield f"ROUND {name} 1 {addr} {pid} 12 {enum} {first} 260 {gap} {stop}"
        for seq in range(1, 13):
            red = 60000000 if name in ("plug", "fast2", "recover", "manual2") and seq == 1 else 30000000
            changed = 0 if phase == "manual" else 200000
            yield f"RGB {name} {seq} {33*(seq-1)} {red} 30000000 30000000 {changed}"
    if phase == "fast" or (phase is None and modern):
        yield "FAST_LIMIT max_gap_ms=10000"
    yield "TASK6_PHASE_OK" if phase else "TASK6_CAPTURE_OK"


class ReopenChecks(unittest.TestCase):
    def test_phases(self):
        for phase, names in EXPECTED.items():
            with self.subTest(phase=phase):
                mode, colors = verify.audit_capture(events(phase))
                self.assertEqual(mode, phase)
                self.assertEqual(tuple(colors), names)
                if phase != "reopen":
                    self.assertEqual(verify.compare(colors[names[-2]], colors[names[-1]]),
                                     "settled within stream")
                log = list(events(phase))
                for bad in (log[1:], log[:-1], log[:-1] + ["TASK6_CAPTURE_OK"],
                            log + log, log + list(events()), ["PHASE unknown"] + log[1:],
                            log[:1] + log[2:], log[:2] + ["PHASE " + phase] + log[2:]):
                    with self.assertRaises(ValueError):
                        verify.audit(bad)

    def test_mixed_runs(self):
        phases = [line for name in EXPECTED for line in events(name)]
        full = list(events())
        for bad in (phases, full + phases, ["PHASE live"] + full, full[:-1] + ["TASK6_PHASE_OK"],
                    ["PHASE plug"] + list(events("fast"))[1:]):
            with self.assertRaises(ValueError):
                verify.audit(bad)

    def test_phase_faults(self):
        cases = [
            ("reopen", "ROUND burst1 1 2", "ROUND burst1 1 3"),
            ("reopen", "EXIT open2 pid=103", "EXIT open2 pid=101"),
            ("reopen", "RUN burst2 bus=1 old=2", "RUN burst2 bus=1 old=3"),
            ("plug", "REMOVE plug old=2 stale=0", "REMOVE plug old=2 stale=1"),
            ("plug", "ENUM plug bus=1 device=3", "ENUM plug bus=1 device=2"),
            ("plug", "ROUND plug_ref 1 3", "ROUND plug_ref 2 3"),
            ("fast", "REMOVE fast2 old=3 stale=0", "REMOVE fast2 old=3 stale=1"),
            ("fast", "1900", "1342"),
            ("fast", "RGB fast2_ref 12 ", "RGB fast2_ref 11 "),
            ("manual", "MANUAL manual1", "MANUAL manual2"),
            ("manual", "close_to_remove_ms=550", "close_to_remove_ms=499"),
            ("manual", "prompt_to_remove_ms=500 close_to_remove_ms=550",
             "prompt_to_remove_ms=120001 close_to_remove_ms=120002"),
            ("manual", "6750", "1892"),
            ("manual", "REMOVE manual2 old=3 stale=0", "REMOVE manual2 old=3 stale=1"),
            ("manual", "RGB manual2 3 ", "RGB manual2 2 "),
            ("manual", "ROUND manual2_ref 1 4", "ROUND manual2_ref 2 4"),
            ("live", "LIVE_CHECK gap_ms=500", ""),
            ("live", "LIVE_CHECK gap_ms=500", "LIVE_CHECK gap_ms=501"),
            ("live", "LIVE_CHECK gap_ms=500", "LIVE_CHECK gap_ms=-1"),
            ("live", "EXIT live pid=102 status=0", "EXIT live pid=102 status=9"),
            ("live", "ROUND live 1 2 102 12", "ROUND live 1 2 102 11"),
            ("live", "REMOVE recover old=2 stale=0", "REMOVE recover old=2 stale=1"),
        ]
        for phase, old, new in cases:
            raw = "\n".join(events(phase))
            with self.subTest(phase=phase, fault=new):
                self.assertIn(old, raw)
                with self.assertRaises(ValueError):
                    verify.audit(raw.replace(old, new).splitlines())

    def test_rapid_enumeration_boundary(self):
        for phase in ("fast", None):
            current = "\n".join(events(phase, modern=True))
            legacy = current.replace("FAST_LIMIT max_gap_ms=10000\n", "")
            for limit, raw in ((10000, current), (5000, legacy)):
                for gap in (limit - 1, limit, limit + 1, 60000):
                    with self.subTest(phase=phase, limit=limit, gap=gap):
                        log = raw.replace("1900", str(gap)).splitlines()
                        if gap <= limit:
                            self.assertEqual(verify.audit_capture(log)[0], phase)
                            continue
                        error = "ordinary reconnect only" if limit == 5000 else "incomplete or mixed"
                        with self.assertRaisesRegex(ValueError, error):
                            verify.audit_capture(log)
                        log[-1] = f"TASK6_ORDINARY_RECONNECT gap_ms={gap}"
                        with self.assertRaisesRegex(ValueError, f"gap_ms={gap} exceeds {limit}"):
                            verify.audit_capture(log)
                        expected = "fast" if gap <= 10000 else "ordinary"
                        self.assertTrue(verify.fast_report(log).endswith(f"replay={expected}"))
                        log[-1] = "TASK6_ORDINARY_RECONNECT gap_ms=0"
                        with self.assertRaisesRegex(ValueError, "incomplete or mixed"):
                            verify.audit_capture(log)
            for bad in ("FAST_LIMIT max_gap_ms=60000", "FAST_LIMIT", "FAST_LIMIT max_gap_ms=10000\n" * 2):
                with self.assertRaises(ValueError):
                    verify.audit_capture(current.replace("FAST_LIMIT max_gap_ms=10000", bad).splitlines())

    def test_manual_separate_from_fast(self):
        raw = "\n".join(events("manual"))
        with self.assertRaisesRegex(ValueError, "missing fast replug interval"):
            verify.fast_report(raw.splitlines())
        for gap in (2000, 4000, 6750):
            timings = []
            mode, colors = verify.audit_capture(raw.replace("6750", str(gap)).splitlines(), timings)
            self.assertEqual(mode, "manual")
            self.assertNotIn("fast2", colors)
            self.assertEqual(timings, [("manual1", 500, 550, 700, 280, -1),
                                       ("manual2", 500, 550, 700, 280, gap)])
        for limit in (120000, 120001):
            timed = raw.replace("enum_ms=700", f"enum_ms={limit}").replace(
                "12 700 280", f"12 {limit} 280").replace("6750", "122000")
            if limit == 120000:
                verify.audit(timed.splitlines())
            else:
                with self.assertRaises(ValueError):
                    verify.audit(timed.splitlines())
        for drop in ("MANUAL ", "RUN "):
            with self.assertRaises(ValueError):
                verify.audit(row for row in events("manual") if not row.startswith(drop))
        with self.assertRaises(ValueError):
            verify.audit(raw.replace("PHASE manual", "PHASE fast").splitlines())

    def test_phase_pid_reuse(self):
        for phase in EXPECTED:
            raw = "\n".join(events(phase))
            reused = raw.replace("pid=102 ", "pid=101 ").replace(" 102 12 ", " 101 12 ")
            with self.subTest(phase=phase), self.assertRaisesRegex(ValueError, "PID"):
                verify.audit(reused.splitlines())

    def test_scene_changes(self):
        for phase, names in [("reopen", ("open1", "open2")), ("plug", ("plug",)),
                             ("fast", ("fast1", "fast2")), ("live", ("recover",))]:
            for name in names:
                for seq in (1, 12):
                    log = list(events(phase))
                    index = next(i for i, s in enumerate(log) if s.startswith(f"RGB {name} {seq} "))
                    log[index] = log[index].rsplit(" ", 1)[0] + " 30720"
                    with self.subTest(phase=phase, name=name, seq=seq), self.assertRaises(ValueError):
                        verify.audit(log)

    def test_modern_full_capture_requires_live_check(self):
        raw = list(events(modern=True))
        self.assertIsNone(verify.audit_capture(raw)[0])
        index = raw.index("LIVE_CHECK gap_ms=500")
        for replacement in ([], ["LIVE_CHECK gap_ms=501"], [raw[index]] * 2):
            with self.subTest(replacement=replacement), self.assertRaises(ValueError):
                verify.audit_capture(raw[:index] + replacement + raw[index + 1:])

    def test_live_timing_and_legacy_capture(self):
        raw = "\n".join(events("live"))
        for stop in (5000, 5001):
            lines = raw.replace("exit_ms=300", f"exit_ms={stop}").replace(
                "260 -1 300\n", f"260 -1 {stop}\n").splitlines()
            if stop == 5000:
                verify.audit(lines)
            else:
                with self.assertRaises(ValueError):
                    verify.audit(lines)
        legacy = list(events())
        modern = legacy.copy()
        index = next(i for i, row in enumerate(modern) if row.startswith("ROUND live "))
        modern.insert(index, "LIVE_CHECK gap_ms=0")
        self.assertEqual(verify.audit(legacy), verify.audit(modern))
        modern[index] = "LIVE_CHECK gap_ms=501"
        with self.assertRaises(ValueError):
            verify.audit(modern)

    def test_recovery_and_color(self):
        raw = "\n".join(events())
        colors = verify.audit(raw.splitlines())
        self.assertEqual(verify.compare(colors["plug"], colors["plug_ref"]), "settled within stream")
        self.assertEqual(verify.compare([50] * 12, colors["plug_ref"]),
                         "red excess still present at end of stream")
        self.assertEqual(verify.compare(colors["plug_ref"], colors["plug"]), "unstable control")
        for old, new in (
            ("REMOVE fast2 old=4 stale=0", "REMOVE fast2 old=4 stale=1"),
            ("EXIT live pid=111 status=0", "EXIT live pid=111 status=9"),
            ("exit_ms=300", "exit_ms=8000"),
            (" 1900 ", " 6000 "),
            ("RGB recover 2 ", "RGB recover 4 "),
            ("30000000 200000", "30000000 0"),
            ("TASK6_CAPTURE_OK", ""),
        ):
            with self.subTest(fault=old), self.assertRaises(ValueError):
                verify.audit(raw.replace(old, new).splitlines())

    def test_decode_and_scene(self):
        from PIL import Image

        jpeg = Path(os.getenv("JPEG_DIR", verify.ROOT.parents[1] /
                    "orangepi-5-plus-uvc-rknn/rknn-yolov8-image/3rdparty/jpeg_turbo"))
        src = r"""
#include <stdio.h>
#include <string.h>
#include "frame.h"
int main(void) {
    static struct image frame, reference;
    memset(&reference, 128, sizeof reference);
    uint8_t bytes[65536];
    size_t n = fread(bytes, 1, sizeof bytes, stdin);
    tjhandle decoder = tjInitDecompress();
    if (!decoder || !decode(decoder, bytes, n, &frame)) return 1;
    struct stats s = measure(&frame, &reference);
    printf("%d %u %u %u\n", s.changed, s.sum[0], s.sum[1], s.sum[2]);
    tjDestroy(decoder);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "check"
            subprocess.run([AARCH64_CC, "-static", "-Wall", "-Wextra", "-Werror",
                            "-I", verify.ROOT, "-I", jpeg / "include", "-x", "c", "-", "-x", "none",
                            jpeg / "Linux/aarch64/libturbojpeg.a", "-lm", "-o", exe],
                           input=src.encode(), check=True)

            def encode(color, size=(640, 480)):
                buf = io.BytesIO()
                Image.new("RGB", size, color).save(buf, "JPEG")
                return buf.getvalue()

            def check(data, expected=0):
                result = subprocess.run(["qemu-aarch64", exe], input=data, stdout=subprocess.PIPE)
                self.assertEqual(result.returncode, expected)
                return list(map(int, result.stdout.split()))

            self.assertEqual(check(encode("gray"))[0], 0)
            red = encode("red")
            changed, r, g, b = check(red + b"\x00\x00")
            self.assertEqual(changed, 640 * 480)
            self.assertGreater(r, g + b)
            for invalid in (b"\xff\xd8\xff\xd9", red[:-2], red[:len(red)//2] + red[-2:],
                            encode("red", (320, 240))):
                check(invalid, 1)


if __name__ == "__main__":
    unittest.main()
