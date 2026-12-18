/* Interactive ROCK 4D regression. Keep all image data in memory. */
#include <dirent.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <libuvc/libuvc.h>
#include "frame.h"
#include "timing.h"

enum { VID = 0x1e45, PID = 0x8022, EXIT_MS = 5000 };
enum { OPERATOR_MS = 120000 };
typedef long long millis;

static millis now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) {
        perror("clock_gettime");
        exit(1);
    }
    return ts.tv_sec * 1000LL + ts.tv_nsec / 1000000;
}

static void require(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "TASK6_FAIL %s\n", what);
        exit(1);
    }
}

struct address { unsigned bus, device; };

static int present(struct address a) {
    char path[64];
    snprintf(path, sizeof path, "/dev/bus/usb/%03u/%03u", a.bus, a.device);
    struct stat st;
    if (!stat(path, &st))
        return 1;
    require(errno == ENOENT, "usbfs stat");
    return 0;
}

/* StarryOS names sysfs entries <bus>-<device>. Read descriptors without
 * opening a usbfs session that might interfere with the capture process. */
static struct address camera(void) {
    DIR *dir = opendir("/sys/bus/usb/devices");
    require(dir != NULL, "USB sysfs");
    struct address result = {0};
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        unsigned bus, device;
        char extra;
        if (sscanf(entry->d_name, "%u-%u%c", &bus, &device, &extra) != 2)
            continue;
        char path[96];
        snprintf(path, sizeof path, "/sys/bus/usb/devices/%u-%u/descriptors", bus, device);
        FILE *fp = fopen(path, "rb");
        if (!fp && errno == ENOENT)
            continue;
        require(fp != NULL, "read USB descriptors");
        uint8_t d[18];
        size_t n = fread(d, 1, sizeof d, fp);
        fclose(fp);
        if (n == sizeof d && (d[8] | d[9] << 8) == VID && (d[10] | d[11] << 8) == PID) {
            require(!result.device, "multiple matching cameras");
            result = (struct address){bus, device};
        }
    }
    closedir(dir);
    return result;
}

struct sample {
    unsigned sequence;
    millis at;
    struct stats stats;
};

/* Only the child writes here. The parent reads after waitpid. */
struct record {
    struct image previous;
    struct sample samples[SAMPLES];
    int count;
    millis started, last, closed;
};

#define UVC(call) do { \
    uvc_error_t rc = (call); \
    if (rc != UVC_SUCCESS) { uvc_perror(rc, #call); goto cleanup; } \
} while (0)

/* Serial prompts must precede input and remain visible when stdout is a file. */
static void announce(const char *line) {
    puts(line);
    fprintf(stderr, "%s\n", line);
    fflush(stderr);
}

static int capture(struct record *r, struct address a, int live) {
    r->started = now();
    r->count = 0;
    uvc_context_t *ctx = NULL;
    uvc_device_t *dev = NULL;
    uvc_device_handle_t *handle = NULL;
    uvc_stream_handle_t *stream = NULL;
    uvc_stream_ctrl_t ctrl = {0};
    tjhandle decoder = tjInitDecompress();
    static struct image frame;
    int ok = 0, active = 0;
    if (!decoder)
        return 1;
    UVC(uvc_init(&ctx, NULL));
    UVC(uvc_find_device(ctx, &dev, VID, PID, NULL));
    if (uvc_get_bus_number(dev) != a.bus || uvc_get_device_address(dev) != a.device) {
        fprintf(stderr, "sysfs and libuvc addresses disagree\n");
        goto cleanup;
    }
    UVC(uvc_open(dev, &handle));
    UVC(uvc_get_stream_ctrl_format_size(handle, &ctrl, UVC_FRAME_FORMAT_MJPEG, WIDTH, HEIGHT, 30));
    UVC(uvc_stream_open_ctrl(handle, &stream, &ctrl));
    UVC(uvc_stream_start(stream, NULL, NULL, 0));
    active = 1;
    for (;;) {
        uvc_frame_t *f = NULL;
        uvc_error_t ret = uvc_stream_get_frame(stream, &f, 100000);
        if (live && r->count >= SAMPLES && !present(a)) {
            ok = 1;
            break;
        }
        if (ret == UVC_ERROR_TIMEOUT || (ret == UVC_SUCCESS && !f))
            continue;
        UVC(ret);
        if (f->frame_format != UVC_FRAME_FORMAT_MJPEG || f->width != WIDTH ||
            f->height != HEIGHT || !decode(decoder, f->data, f->data_bytes, &frame)) {
            fprintf(stderr, "invalid MJPEG sequence=%u bytes=%zu width=%u height=%u\n",
                    f->sequence, f->data_bytes, f->width, f->height);
            goto cleanup;
        }
        r->last = now();
        if (r->count < SAMPLES) {
            if (f->sequence != (unsigned)r->count + 1) {
                fprintf(stderr, "non-consecutive frames at sequence=%u\n", f->sequence);
                goto cleanup;
            }
            r->samples[r->count] = (struct sample){f->sequence, r->last, measure(&frame, &r->previous)};
        }
        if (++r->count == SAMPLES) {
            r->previous = frame;
            if (!live) {
                ok = 1;
                break;
            }
            announce("LIVE: unplug NOW while streaming. Keep disconnected until INSERT.");
        }
    }
cleanup:
    if (active && uvc_stream_stop(stream) != UVC_SUCCESS)
        ok = 0;
    if (stream) uvc_stream_close(stream);
    if (handle) uvc_close(handle);
    if (dev) uvc_unref_device(dev);
    if (ctx) uvc_exit(ctx);
    tjDestroy(decoder);
    r->closed = now();
    return !ok;
}

static void ready(const char *prompt) {
    announce(prompt);
    require(getchar() == '\n', "press Enter only");
}

enum mode { BASE, REOPEN, PLUG, RAPID, CONTROL, LIVE, RECOVER, MANUAL };

static millis run(struct record *r, const char *name, enum mode mode) {
    static struct address current;
    static millis detected;
    struct address old = current;
    millis enumeration = -1, gap = -1, gone = -1;
    printf("RUN %s bus=%u old=%u\n", name, old.bus, old.device);
    int plug = mode == PLUG || mode == RAPID || mode == RECOVER || mode == MANUAL;
    if (plug) {
        millis prior = detected;
        if (mode != RECOVER) {
            require(present(old), "old address missing before unplug");
            millis prompt = now();
            announce("UNPLUG now. Keep disconnected until INSERT.");
            millis limit = prompt + (mode == MANUAL ? OPERATOR_MS : 20000);
            while (present(old) && now() < limit)
                usleep(10000);
            if (mode == MANUAL) {
                millis removed = now();
                require(removed <= limit && !present(old), "unplug timeout");
                printf("MANUAL %s prompt_to_remove_ms=%lld close_to_remove_ms=%lld\n",
                       name, removed - prompt, removed - r->closed);
            }
        }
        int stale = present(old);
        printf("REMOVE %s old=%u stale=%d\n", name, old.device, stale);
        require(!stale && !camera().device, "old camera still visible");
        if (mode != RAPID && mode != MANUAL)
            ready("Change scene. Press Enter just before inserting.");
        require(!camera().device, "camera reconnected before measurement");
        millis window = mode == MANUAL ? OPERATOR_MS : 15000;
        announce("INSERT now.");
        millis mark = now();
        do {
            current = camera();
            if (current.device && present(current))
                break;
            usleep(10000);
        } while (now() - mark < window);
        detected = now();
        enumeration = detected - mark;
        require(current.device && present(current) && enumeration <= window, "enumeration timeout");
        if (mode == RAPID || (mode == MANUAL && prior))
            gap = detected - prior;
        stale = present(old);
        printf("ENUM %s bus=%u device=%u old=%u stale=%d enum_ms=%lld gap_ms=%lld\n",
               name, current.bus, current.device, old.device, stale, enumeration, gap);
        require(current.bus == old.bus && !stale, "bus changed or old address remains");
        if (mode == RAPID)
            require(prior > 0 && gap > 0 && detected - enumeration >= r->closed,
                    "invalid interval between enumerations");
    } else {
        if (mode == BASE || mode == REOPEN)
            ready("Set next scene and press Enter.");
        current = camera();
        require(current.device && present(current), "camera not present");
        require(mode == BASE || (old.bus == current.bus && old.device == current.device),
                "address changed without replug");
    }

    pid_t pid = fork();
    require(pid >= 0, "fork");
    if (!pid)
        _exit(capture(r, current, mode == LIVE));
    int status;
    millis limit = now() + (mode == LIVE ? 30000 : 15000);
    for (;;) {
        if (mode == LIVE && gone < 0 && !present(current))
            gone = now();
        pid_t done = waitpid(pid, &status, WNOHANG);
        if (done == pid)
            break;
        require(done == 0 || errno == EINTR, "waitpid");
        if (now() >= (gone < 0 ? limit : gone + EXIT_MS)) {
            kill(pid, SIGKILL);
            waitpid(pid, &status, 0);
            require(0, "capture or disconnect timeout");
        }
        usleep(10000);
    }
    millis end = now();
    if (mode == LIVE && gone < 0 && !present(current))
        gone = end;
    millis exit_ms = gone < 0 ? -1 : end - gone;
    printf("EXIT %s pid=%d status=%d exit_ms=%lld\n", name, pid, status, exit_ms);
    require(WIFEXITED(status) && !WEXITSTATUS(status) && r->count >= SAMPLES, "capture failed");
    if (mode == LIVE && gone >= 0)
        printf("LIVE_CHECK gap_ms=%lld\n", llabs(gone - r->last));
    if (mode == LIVE)
        require(gone >= 0 && !present(current) && exit_ms <= EXIT_MS &&
                llabs(gone - r->last) <= 500, "stream not active at disconnect");
    else
        require(present(current), "camera lost during capture");
    millis first = r->samples[0].at;
    printf("ROUND %s %u %u %d %d %lld %lld %lld %lld %lld\n", name, current.bus,
           current.device, pid, r->count, enumeration, plug ? first - detected : -1,
           first - r->started, gap, exit_ms);
    for (int i = 0; i < SAMPLES; ++i) {
        const struct sample *s = &r->samples[i];
        const unsigned *sum = s->stats.sum;
        printf("RGB %s %u %lld %u %u %u %d\n", name, s->sequence, s->at - first,
               sum[0], sum[1], sum[2], s->stats.changed);
    }
    if (mode == REOPEN || (plug && mode != MANUAL))
        require(r->samples[0].stats.changed > PIXELS / 10 &&
                r->samples[SAMPLES-1].stats.changed > PIXELS / 10, "scene did not change");
    return gap;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    struct record *r = mmap(NULL, sizeof *r, PROT_READ | PROT_WRITE,
                            MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    require(r != MAP_FAILED, "shared buffer");
    millis fast_gap = -1;
    int all = argc == 1;
    int reopen = all || (argc == 2 && !strcmp(argv[1], "reopen"));
    int plug = all || (argc == 2 && !strcmp(argv[1], "plug"));
    int fast = all || (argc == 2 && !strcmp(argv[1], "fast"));
    int live = all || (argc == 2 && !strcmp(argv[1], "live"));
    int manual = argc == 2 && !strcmp(argv[1], "manual");
    require(reopen || plug || fast || live || manual, "expected reopen, plug, fast, live or manual");
    if (!all) printf("PHASE %s\n", argv[1]);
    run(r, "base", BASE);
    if (manual) {
        ready("ARM manual two reattachments, same scene. Press Enter when ready.");
        run(r, "manual1", MANUAL);
        run(r, "manual2", MANUAL);
        run(r, "manual2_ref", CONTROL);
    }
    if (reopen) {
        run(r, "open1", REOPEN);
        run(r, "open2", REOPEN);
        run(r, "burst1", CONTROL);
        run(r, "burst2", CONTROL);
    }
    if (plug) {
        ready("ARM plug A to B normal unplug. Press Enter when ready.");
        run(r, "plug", PLUG);
        run(r, "plug_ref", CONTROL);
    }
    if (fast) {
        ready("ARM fast1 B to A then A to B rapid unplug. Press Enter when ready.");
        run(r, "fast1", PLUG);
        announce("Switch scene during the next unplug. No Enter for fast2.");
        fast_gap = run(r, "fast2", RAPID);
        run(r, "fast2_ref", CONTROL);
    }
    if (live) {
        ready("ARM live B live stream unplug. Press Enter when ready.");
        run(r, "live", LIVE);
        run(r, "recover", RECOVER);
        run(r, "recover_ref", CONTROL);
    }
    if (fast_gap > FAST_GAP_LIMIT_MS) {
        printf("TASK6_ORDINARY_RECONNECT gap_ms=%lld\n", fast_gap);
        return 2;
    }
    announce(all ? "TASK6_CAPTURE_OK" : "TASK6_PHASE_OK");
    return 0;
}
