/* Two independent fail-closed 900-sample tests for ROCK 4D. Never replace a
 * failed observation. A rejected image permanently invalidates its run. */
#include <errno.h>
#include <pthread.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <libuvc/libuvc.h>
#include "frame.h"
#include "transport.h"

enum { N = 900, PERIOD = 333 };
extern char **environ;
static atomic_int stop_query, query_failed;
static int query_count;
static long long stream_start;

static long long ms(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) _exit(8);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

static void *query_loop(void *unused) {
    (void)unused;
    char *const cmd[] = {"../../esp_status", "--get-status", NULL};
    long long prev = stream_start;
    for (;;) {
        while (!atomic_load(&stop_query) && ms() - prev < PERIOD) usleep(5000);
        if (atomic_load(&stop_query)) break;
        long long now = ms();
        if (now - prev > 500) {
            fprintf(stderr, "QUERY_LATE %lld %lld\n", now, now - prev);
            atomic_store(&query_failed, 1);
            break;
        }
        prev = now;
        printf("QUERY %d %lld\n", ++query_count, now);
        pid_t pid, got;
        int status = 0, rc = posix_spawn(&pid, cmd[0], NULL, NULL, cmd, environ);
        if (!rc) {
            do { got = waitpid(pid, &status, 0); } while (got < 0 && errno == EINTR);
            if (got != pid || !WIFEXITED(status)) rc = -1;
            else rc = WEXITSTATUS(status);
        }
        printf("REPLY %d %lld %d\n", query_count, ms(), rc);
        if (rc) {
            fprintf(stderr, "QUERY_ERROR %d %d\n", query_count, rc);
            atomic_store(&query_failed, 1);
            break;
        }
    }
    return NULL;
}

static int desired(unsigned dt, unsigned fps) {
    return dt && llabs((long long)dt * fps - 10000000) <= fps;
}

/* libuvc selects the integer quotient 10^7/interval. Require the actual
 * interval to be advertised at 640x480 MJPEG and to match PROBE and COMMIT. */
static unsigned supported(uvc_device_handle_t *handle, unsigned fps) {
    unsigned match = 0;
    for (const uvc_format_desc_t *fmt = uvc_get_format_descs(handle); fmt; fmt = fmt->next) {
        if (fmt->bDescriptorSubtype != UVC_VS_FORMAT_MJPEG) continue;
        for (const uvc_frame_desc_t *f = fmt->frame_descs; f; f = f->next) {
            if (f->wWidth != WIDTH || f->wHeight != HEIGHT) continue;
            if (f->intervals) {
                for (const uint32_t *p = f->intervals; *p; ++p) {
                    printf("MODE %u %u %u\n", fmt->bFormatIndex, f->bFrameIndex, *p);
                    if (desired(*p, fps) && !match) match = *p;
                }
            } else {
                unsigned dt = 10000000 / fps;
                unsigned low = f->dwMinFrameInterval, step = f->dwFrameIntervalStep;
                printf("RANGE %u %u %u %u %u\n", fmt->bFormatIndex, f->bFrameIndex,
                       low, f->dwMaxFrameInterval, step);
                if (dt >= low && dt <= f->dwMaxFrameInterval &&
                    (low == dt || (step && (dt - low) % step == 0)) && !match) match = dt;
            }
        }
    }
    return match;
}

static void describe_bad_jpeg(tjhandle d, const uvc_frame_t *f, long long when,
                              int format_ok) {
    const unsigned char *p = f->data;
    size_t n = f->data_bytes, eoi = n;
    if (!format_ok) {
        fprintf(stderr, "FORMAT_ERROR %lld seq=%u fmt=%d width=%u height=%u n=%zu\n",
                when, f->sequence, f->frame_format, f->width, f->height, n);
        return;
    }
    while (eoi > 3 && (p[eoi-2] != 0xff || p[eoi-1] != 0xd9)) --eoi;
    const char *why = n < 4 || p[0] != 0xff || p[1] != 0xd8 ? "missing SOI" :
                      eoi < 4 ? "missing EOI" : tjGetErrorStr2(d);
    fprintf(stderr, "JPEG_ERROR %lld seq=%u n=%zu eoi=%zu detail=%s\n",
            when, f->sequence, n, eoi >= 4 ? eoi : 0, why);
}

#define UVC(call) do { int result_ = (call); if (result_ != 0) { \
    fprintf(stderr, "UVC_ERROR %d %s\n", result_, #call); goto out; } } while (0)
#define NEED(test, label) do { if (!(test)) { fprintf(stderr, "FAIL %s\n", label); goto out; } } while (0)

int main(int argc, char **argv) {
    if (argc != 3 || (strcmp(argv[1], "solo") && strcmp(argv[1], "cdc")) ||
        (strcmp(argv[2], "30") && strcmp(argv[2], "15") && strcmp(argv[2], "10"))) {
        fputs("usage: strict-cam solo|cdc 30|15|10\n", stderr);
        return 2;
    }
    const unsigned fps = (unsigned)atoi(argv[2]);
    const int cdc = !strcmp(argv[1], "cdc");
    uvc_context_t *ctx = NULL;
    uvc_device_t *dev = NULL;
    uvc_device_handle_t *handle = NULL;
    uvc_stream_handle_t *stream = NULL;
    uvc_stream_ctrl_t ctrl = {0};
    FILE *frames = NULL;
    static struct image rgb, black;
    tjhandle decoder = NULL;
    int started = 0, launched = 0, rc = 1;
    pthread_t worker;
    unsigned ok = 0, seen = 0, seq_bad = 0, late = 0, prev = 0;
    long long first = 0, last = 0, last_valid = 0, max_gap = 0, max_valid_gap = 0;
    setbuf(stdout, NULL);
    static char errors[131072];
    if (setvbuf(stderr, errors, _IOFBF, sizeof errors)) return 1;
    printf("TEST %s %u 640 480 %u\n", argv[1], fps, N);
    frames = fopen("frames.txt", "wxe");
    NEED(frames, "new directory required");
    decoder = tjInitDecompress();
    NEED(decoder, "TurboJPEG");
    UVC(uvc_init(&ctx, NULL));
    UVC(uvc_find_device(ctx, &dev, 0x1e45, 0x8022, NULL));
    NEED(uvc_get_bus_number(dev) == 1, "upper camera bus");
    printf("CAM %u %u 1e45:8022\n", uvc_get_bus_number(dev), uvc_get_device_address(dev));
    UVC(uvc_open(dev, &handle));
    unsigned dt = supported(handle, fps);
    if (!dt) {
        fprintf(stderr, "UNSUPPORTED 640x480 MJPEG %u fps\n", fps);
        rc = 77;
        goto out;
    }
    UVC(uvc_get_stream_ctrl_format_size(handle, &ctrl, UVC_FRAME_FORMAT_MJPEG,
                                        WIDTH, HEIGHT, 10000000 / dt));
    NEED(usb.have_get && ctrl.dwFrameInterval == dt && usb.interval == dt &&
         ctrl.bInterfaceNumber == usb.iface && ctrl.bFormatIndex == usb.format &&
         ctrl.bFrameIndex == usb.frame, "negotiated mode");
    UVC(uvc_stream_open_ctrl(handle, &stream, &ctrl));
    NEED(usb.have_commit, "commit response");
    UVC(uvc_stream_start(stream, NULL, NULL, 0));
    started = 1;
    stream_start = ms();
    printf("STREAM %lld %u %u %u %s %02x %u %u %u\n", stream_start, ctrl.dwFrameInterval,
           ctrl.dwMaxVideoFrameSize, ctrl.dwMaxPayloadTransferSize, usb.iso ? "iso" : "bulk",
           usb.endpoint, usb.alt, usb.packet_size, usb.packets_per_transfer);
    NEED(usb.first_submit && usb.packet_size && (usb.endpoint & 0x80) &&
         (!usb.iso || usb.alt), "stream transfer type");
    if (cdc) {
        NEED(!pthread_create(&worker, NULL, query_loop, NULL), "CDC thread");
        launched = 1;
    }
    while (seen < N) {
        uvc_frame_t *f = NULL;
        UVC(uvc_stream_get_frame(stream, &f, 1000000));
        NEED(f, "no frame");
        int format_ok = f->frame_format == UVC_FRAME_FORMAT_MJPEG && f->width == WIDTH &&
                        f->height == HEIGHT && f->data && f->data_bytes;
        int good = format_ok && decode(decoder, f->data, f->data_bytes, &rgb);
        long long at = ms();
        if (!seen) first = at;
        if (seen && at - last > max_gap) max_gap = at - last;
        if (at - (last_valid ? last_valid : stream_start) > 1000) {
            fprintf(stderr, "VALID_TIMEOUT %lld %u\n", at, f->sequence);
            ++late;
        }
        if (f->sequence != prev + 1) {
            fprintf(stderr, "SEQUENCE_ERROR %lld expected=%u got=%u\n", at, prev + 1, f->sequence);
            ++seq_bad;
        }
        unsigned sum = 0;
        if (good) {
            if (ok && at - last_valid > max_valid_gap) max_valid_gap = at - last_valid;
            last_valid = at;
            ++ok;
            struct stats st = measure(&rgb, &black);
            sum = st.sum[0] + st.sum[1] + st.sum[2];
        } else {
            describe_bad_jpeg(decoder, f, at, format_ok);
        }
        prev = f->sequence;
        last = at;
        ++seen;
        NEED(fprintf(frames, "%u %u %lld %zu %d %u %u %u %u %u\n", seen, prev,
                     at, (size_t)f->data_bytes, good, sum, atomic_load(&usb.xfer_errors),
                     atomic_load(&usb.packet_errors), atomic_load(&usb.header_errors),
                     atomic_load(&usb.error_bits)) > 0, "frame write");
        if (late || atomic_load(&query_failed)) break;
    }
    rc = 0;
out:
    atomic_store(&stop_query, 1);
    atomic_store(&usb.stopped, 1);
    if (started && uvc_stream_stop(stream)) { fputs("FAIL stop\n", stderr); rc = 1; }
    if (stream) uvc_stream_close(stream);
    if (handle) uvc_close(handle);
    if (dev) uvc_unref_device(dev);
    if (ctx) uvc_exit(ctx);
    if (decoder && tjDestroy(decoder)) rc = 1;
    if (frames) {
        int io_error = ferror(frames);
        if (fclose(frames) || io_error) rc = 1;
    }
    if (launched && pthread_join(worker, NULL)) rc = 1;
    if (save_order()) rc = 1;
    unsigned xe = usb.xfer_errors, pe = usb.packet_errors;
    unsigned he = usb.header_errors, be = usb.error_bits;
    printf("RAW_STATS %u %u\n", atomic_load(&usb.raw_urbs), atomic_load(&usb.raw_errors));
    printf("USB_STATS %u %u %u %u %u %u %u\n", atomic_load(&usb.xfers),
           atomic_load(&usb.packets), atomic_load(&usb.empty), xe, pe, he, be);
    if (!rc && (seen != N || ok != N || seq_bad || late || xe || pe || he || be ||
                !usb.xfers || !usb.packets || usb.raw_errors || (usb.iso && !usb.raw_urbs) ||
                atomic_load(&query_failed) ||
                (cdc && !query_count))) rc = 1;
    printf("SUMMARY %u %u %u %u %u %lld %lld %lld %d %d\n",
           seen, ok, seen - ok, seq_bad, late, max_gap, max_valid_gap, last - first, query_count, rc);
    if (fflush(stdout) || ferror(stdout) || fflush(stderr) || ferror(stderr)) return 1;
    return rc;
}
