"""Inject failures into synthetic events; do not open any USB devices."""
import unittest

from audit import audit


def capture():
    for i in range(4):
        t = 1000 + 3000 * i
        if i:
            yield f"DUAL UNPLUG {i} {t-1800} 1 2 2 2 2 {i+2}"
            yield f"DUAL REMOVED {i} {t-1500} 1 2 2 2 0 0"
            yield f"DUAL INSERT {i} {t-500} 1 2 2 2 0 0"
            yield f"DUAL ENUM {i} {t} 1 2 2 2 2 {i+3}"
        yield f"DUAL QUERY {i} {t} 1 2 2 2 2 {i+3}"
        yield "USB /dev/bus/usb/001/002 1e45:8022"
        yield "USB /dev/bus/usb/002/002 1a40:0101"
        yield f"USB /dev/bus/usb/002/{i+3:03} 303a:1001"
        yield "CDC data=1 tx=01 rx=81"
        yield "GET_STATUS TX aa 55 21 00 21"
        yield ("STATUS RX aa 55 91 07 00 00 00 00 00 00 00 96 xor=OK state=0 rpm0=0 rpm1=0 "
               f"distActive=0 result=0 start_ms={t} elapsed_ms=2")
        yield "PASS ESP32 stationary GET_STATUS"
        yield f"DUAL REPLY {i} {t+3} 1 2 2 2 2 {i+3}"
    yield "DUAL_DONE 240"


class TestConcurrent(unittest.TestCase):
    def test_report_rejects_without_counting_them_as_frames(self):
        events = "\n".join(capture())
        frames = [f"{i} {i*50} 123456" for i in range(1, 241)]
        frames[49] = "REJECT 50 2500 21744"
        raw = "\n".join(["TRACK_REJECTS 1"] + frames + ["REJECTED 1"])
        one_less = events.replace("DUAL_DONE 240", "DUAL_DONE 239")
        self.assertEqual(audit(one_less, raw), (239, 100))
        with self.assertRaises(ValueError):
            audit(events, raw)
        with self.assertRaises(ValueError):
            audit(one_less, raw.replace("REJECTED 1", "REJECTED 0"))
        for i in range(50, 73):
            frames[i-1] = f"REJECT {i} {i*50} 16000"
        raw = "\n".join(["TRACK_REJECTS 1"] + frames + ["REJECTED 23"])
        with self.assertRaisesRegex(ValueError, "gap"):
            audit(events.replace("DUAL_DONE 240", "DUAL_DONE 217"), raw)

    def test_stream_must_cover_three_reconnects_and_stationary_replies(self):
        events = "\n".join(capture())
        frames = [f"{i} {i*50} 123456" for i in range(1, 241)]
        raw = "\n".join(frames)
        self.assertEqual(audit(events, raw), (240, 50))
        for old, new in [("2 2 0 0", "2 2 2 3"), ("ENUM 1 4000 1 2 2 2 2 4", "ENUM 1 4000 1 2 2 2 2 3"),
                         ("002/006", "002/004"), ("rpm1=0", "rpm1=1"), ("00 96", "00 ff"),
                         ("DUAL_DONE 240", "")]:
            with self.subTest(fault=old), self.assertRaises(ValueError):
                audit(events.replace(old, new), raw)
        with self.assertRaisesRegex(ValueError, "gap"):
            audit(events, "\n".join(frames[:50] + frames[71:]))

    def test_short_disconnect_or_missing_tail_is_not_a_completed_run(self):
        events = "\n".join(capture())
        frames = [f"{i} {i*50} 123456" for i in range(1, 241)]
        with self.assertRaisesRegex(ValueError, "absence shorter"):
            audit(events.replace("INSERT 1 3500", "INSERT 1 3499"), "\n".join(frames))
        with self.assertRaisesRegex(ValueError, "before final status"):
            audit(events.replace("DUAL_DONE 240", "DUAL_DONE 211"), "\n".join(frames[:211]))
