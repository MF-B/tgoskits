"""Host-only fault injection. All USB paths are replaced with temporary files."""
from pathlib import Path
import os
import re
import select
import subprocess as sp
import tempfile
import unittest

root = Path(__file__).resolve().parent

mock_uvc = r'''
#include <stdlib.h>
typedef int uvc_context_t, uvc_device_t, uvc_device_handle_t;
typedef int uvc_stream_handle_t, uvc_stream_ctrl_t, uvc_error_t;
enum { UVC_FRAME_FORMAT_MJPEG=7, UVC_SUCCESS=0, UVC_ERROR_TIMEOUT=-7 };
typedef struct {
    int frame_format, width, height;
    unsigned char *data;
    size_t data_bytes;
    unsigned sequence;
} uvc_frame_t;
static int token;
static int mode(const char *m) { return !strcmp(getenv("FAULT"), m); }
static int uvc_init(int **p, void *unused) { *p = &token; return 0; }
static int uvc_find_device(int *c, int **p, int v, int d, char *s) { *p = &token; return 0; }
static unsigned uvc_get_bus_number(int *p) { return 1; }
static unsigned uvc_get_device_address(int *p) { return 2; }
static int uvc_open(int *d, int **p) {
    if (mode("open")) return -6;
    *p = &token;
    return 0;
}
static int uvc_get_stream_ctrl_format_size(int *d, int *c, int f, int w, int h, int fps) {
    return mode("ctrl") ? -2 : 0;
}
static int uvc_stream_open_ctrl(int *d, int **p, int *c) { *p = &token; return 0; }
static int uvc_stream_start(int *s, void *cb, void *a, int f) { return mode("start") ? -2 : 0; }
static int uvc_stream_get_frame(int *s, uvc_frame_t **frame, int wait) {
    static unsigned char data[]={0xff,0xd8,0xff,0xd9};
    static uvc_frame_t f={UVC_FRAME_FORMAT_MJPEG,640,480,data,sizeof data,0};
    usleep(10000);
    if (wait != 100000 || mode("frame") ||
        (mode("during_arm") && f.sequence == 40)) return -9;
    if (mode("timeout")) return UVC_ERROR_TIMEOUT;
    if (mode("invalid")) f.width=0;
    f.sequence++;
    *frame=&f;
    return 0;
}
static void uvc_perror(int e, const char *name) { fprintf(stderr, "MOCK %s %d\n", name,e); }
static int uvc_stream_stop(int *s) { puts("closed:stop"); return mode("stop") ? -5 : 0; }
static void uvc_stream_close(int *s) { puts("closed:stream"); }
static void uvc_close(int *h) { puts("closed:camera"); }
static void uvc_unref_device(int *d) { puts("closed:dev"); }
static void uvc_exit(int *c) { puts("closed:context"); }
'''
mock_frame = r'''
enum { WIDTH = 640, HEIGHT = 480, SAMPLES = 12 };
typedef void *tjhandle;
struct image { unsigned value; };
struct stats { unsigned sum[3]; };
static tjhandle tjInitDecompress(void) { return &token; }
static int decode(tjhandle d, const void *p, size_t n, struct image *image) { return 1; }
static struct stats measure(const struct image *a, const struct image *b) {
    return (struct stats){{1, 1, 1}};
}
static int tjDestroy(tjhandle d) { puts("closed:jpeg"); return 0; }
'''


def device(tmp, bus, dev, vendor, product, remove=False):
    path = tmp / "sys" / f"{bus}-{dev}"
    node = tmp / "usb" / f"{bus:03}" / f"{dev:03}"
    if remove:
        node.unlink()
        path.rename(tmp / f"gone-{bus}-{dev}")
        return
    # Publish only fully populated descriptors, even if the worker is scanning.
    staging = tmp / "staging"
    staging.mkdir()
    (staging / "descriptors").write_bytes(
        bytes([18, 1]) + bytes(6) + vendor.to_bytes(2, "little")
        + product.to_bytes(2, "little") + bytes(6))
    node.parent.mkdir(parents=True, exist_ok=True)
    node.touch()
    path.parent.mkdir(exist_ok=True)
    staging.rename(path)


def exercise_cycles(child, folder):
    errors = ""
    dev = 3
    while True:
        if not select.select([child.stderr], [], [], 5)[0]:
            raise TimeoutError(errors)
        row = child.stderr.readline().decode()
        if not row:
            return errors
        errors += row
        if row.startswith("ARM "):
            child.stdin.write(b"\n")
            child.stdin.flush()
        elif row.startswith("DUAL UNPLUG "):
            device(folder, 2, dev, 0, 0, True)
        elif row.startswith("DUAL INSERT "):
            dev += 1
            device(folder, 2, dev, 0x303a, 0x1001)


class TestCleanup(unittest.TestCase):
    def test_camera_released_on_success_and_failures(self):
        with tempfile.TemporaryDirectory() as dirname:
            tmp = Path(dirname)
            (tmp / "libuvc").mkdir()
            (tmp / "libuvc/libuvc.h").write_text(mock_uvc)
            (tmp / "frame.h").write_text(mock_frame)
            code = (root / "concurrent.c").read_text()
            code = code.replace("/sys/bus/usb/devices", "sys").replace("/dev/bus/usb/", "usb/")
            self.assertNotIn('"/dev/', code)
            self.assertNotIn('"/sys/', code)
            (tmp / "mock.c").write_text(code)
            sp.run(["gcc", "-std=gnu11", "-O2", "-pthread", "-Wall", "-Werror", "-Wshadow",
                    "-I.", "mock.c", "-o", "mock"], check=True, cwd=tmp)
            for fault in ("open", "ctrl", "start", "frame", "timeout", "invalid", "spawn",
                          "query", "badkey", "during_arm", "success", "stop"):
                with self.subTest(fault=fault):
                    self.run_case(tmp / fault, fault)

    def run_case(self, folder, fault):
        folder.mkdir()
        device(folder, 1, 2, 0x1e45, 0x8022)
        device(folder, 2, 2, 0x1a40, 0x0101)
        device(folder, 2, 3, 0x303a, 0x1001)
        if fault != "spawn":
            cmd = folder / "esp_status"
            cmd.write_text('#!/bin/sh\n[ "$#" = 1 ] && [ "$1" = --get-status ] && [ "$FAULT" != query ]\n')
            cmd.chmod(0o755)
        with sp.Popen(["../mock"], cwd=folder, bufsize=0, stdin=sp.PIPE, stdout=sp.PIPE,
                      stderr=sp.PIPE, env=dict(os.environ, FAULT=fault)) as child:
            try:
                errors = ""
                if fault in ("success", "stop"):
                    errors = exercise_cycles(child, folder)
                elif fault == "during_arm":
                    # Leave stdin open without an Enter. Capture must still terminate.
                    child.wait(timeout=5)
                out, rest = child.communicate(input=b"x" if fault == "badkey" else None, timeout=5)
                out = out.decode()
                errors += rest.decode()
            finally:
                if child.poll() is None:
                    child.kill()
            expected = ["stop", "stream", "camera", "dev", "context", "jpeg"]
            expected = expected[{"open": 3, "ctrl": 2, "start": 1}.get(fault, 0):]
            closed = [row[7:] for row in out.splitlines() if row.startswith("closed:")]
            self.assertEqual(closed, expected, errors)
            if fault == "success":
                self.assertEqual(child.returncode, 0, errors)
                self.assertEqual(out.count("DUAL_DONE "), 1)
                self.assertNotIn("DUAL_FAIL", errors)
                self.assertEqual(len(re.findall(r"^DUAL REPLY ", out, re.M)), 4)
                self.assertEqual(errors.count("ARM "), 6)
                self.assertEqual(int(out.split("DUAL_DONE ")[1]),
                                 len((folder / "frames.log").read_text().splitlines()))
            else:
                self.assertEqual(child.returncode, 1, errors)
                self.assertIn("DUAL_FAIL ", errors)
                self.assertNotIn("DUAL_DONE ", out)
                if fault == "during_arm":
                    self.assertIn("ARM UNPLUG ESP 1.", errors)
                    self.assertIn("MOCK rc -9", errors)
                if fault == "stop":
                    self.assertIn("uvc_stream_stop", errors)
                if fault in ("query", "spawn"):
                    self.assertIn("stationary CDC query", errors)


if __name__ == "__main__":
    unittest.main()
