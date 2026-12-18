/* ROCK 4D only. The worker invokes the stationary status reader with fixed arguments. */
#include <dirent.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <libuvc/libuvc.h>
#include "frame.h"

struct address { unsigned bus, dev; };
struct topology { struct address cam, hub, esp; };
static atomic_int failed, finished;
extern char **environ;

/* Only main owns UVC resources. An error in either thread stops the other. */
static int fail(const char *where) {
    if (!atomic_exchange(&failed, 1))
        fprintf(stderr, "DUAL_FAIL %s\n", where);
    return 0;
}

static long long ms(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) {
        fail("clock");
        return -1;
    }
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

static int present(struct address a) {
    char path[80];
    struct stat st;
    snprintf(path, sizeof path, "/dev/bus/usb/%03u/%03u", a.bus, a.dev);
    if (!stat(path, &st)) return 1;
    if (errno == ENOENT) return 0;
    fail("stat usbfs");
    return -1;
}

static int scan(struct topology *result) {
    *result = (struct topology){0};
    DIR *dir = opendir("/sys/bus/usb/devices");
    if (!dir) return fail("USB sysfs");
    while (!atomic_load(&failed)) {
        errno = 0;
        struct dirent *ent = readdir(dir);
        if (!ent) {
            if (errno) fail("USB sysfs read");
            break;
        }
        struct address a;
        char extra, path[96];
        if (sscanf(ent->d_name, "%u-%u%c", &a.bus, &a.dev, &extra) != 2) continue;
        snprintf(path, sizeof path, "/sys/bus/usb/devices/%u-%u/descriptors", a.bus, a.dev);
        FILE *f = fopen(path, "rb");
        if (!f && errno == ENOENT) continue;
        if (!f) {
            fail("descriptor open");
            break;
        }
        unsigned char d[18];
        size_t size = fread(d, 1, sizeof d, f);
        if (fclose(f) || size != sizeof d || d[0] != sizeof d || d[1] != 1) {
            fail("descriptor read");
            break;
        }
        unsigned vid = d[8] + 256 * d[9], pid = d[10] + 256 * d[11];
        struct address *slot = NULL;
        if (vid == 0x1e45 && pid == 0x8022) slot = &result->cam;
        if (vid == 0x1a40 && pid == 0x0101) slot = &result->hub;
        if (vid == 0x303a && pid == 0x1001) slot = &result->esp;
        if (slot) {
            if (slot->dev) {
                fail("duplicate or stale USB device");
                break;
            }
            *slot = a;
        }
    }
    if (closedir(dir)) return fail("USB sysfs close");
    return !atomic_load(&failed);
}

static int same(struct address a, struct address b) {
    return a.bus == b.bus && a.dev == b.dev;
}

static int event(const char *name, int i, struct topology t) {
    char row[160];
    long long at = ms();
    if (atomic_load(&failed)) return 0;
    snprintf(row, sizeof row, "DUAL %s %d %lld %u %u %u %u %u %u", name, i, at,
             t.cam.bus, t.cam.dev, t.hub.bus, t.hub.dev, t.esp.bus, t.esp.dev);
    if (puts(row) == EOF || fprintf(stderr, "%s\n", row) < 0 || fflush(stderr))
        return fail("event log");
    return 1;
}

static int wait_for(struct topology old, int attach, struct topology *out) {
    long long limit = ms() + 20000;
    do {
        struct topology t;
        if (!scan(&t)) return 0;
        if (!same(t.cam, old.cam) || !same(t.hub, old.hub) ||
            present(t.cam) != 1 || present(t.hub) != 1)
            return fail("camera or hub moved");
        if (attach) {
            if (t.esp.dev && present(t.esp) == 1) {
                if (t.esp.bus != old.hub.bus || present(old.esp) != 0)
                    return fail("wrong bus or stale address");
                *out = t;
                return 1;
            }
        } else if (!t.esp.dev && present(old.esp) == 0) {
            *out = t;
            return 1;
        }
        usleep(50000);
    } while (!atomic_load(&failed) && ms() < limit);
    return fail(attach ? "enumeration timeout" : "removal timeout");
}

/* Freeze only the total active run clock during each human setup window.
 * The camera still streams, and each frame and USB action retains its deadline. */
static atomic_llong waiting, paused;
static int arm(const char *step, int round) {
    long long begin = ms();
    if (atomic_load(&failed)) return 0;
    atomic_store(&waiting, begin - atomic_load(&paused));
    if (fprintf(stderr, "ARM %s ESP %d. Press Enter when ready. Wait for DUAL %s.\n",
                step, round, step) < 0 || fflush(stderr))
        return fail("prompt");
    /* A camera error must also wake a worker waiting for the next Enter. */
    struct pollfd input = { .fd = STDIN_FILENO, .events = POLLIN };
    while (!atomic_load(&failed)) {
        int n = poll(&input, 1, 100);
        if (!n || (n < 0 && errno == EINTR)) continue;
        if (n < 0 || !(input.revents & POLLIN)) return fail("press Enter only");
        if (atomic_load(&failed)) return 0;
        char key;
        if (read(STDIN_FILENO, &key, 1) != 1 || key != '\n')
            return fail("press Enter only");
        atomic_fetch_add(&paused, ms() - begin);
        atomic_store(&waiting, 0);
        return !atomic_load(&failed);
    }
    return 0;
}

static long long active_ms(long long start) {
    long long frozen = atomic_load(&waiting);
    return (frozen ? frozen : ms() - atomic_load(&paused)) - start;
}

/* Same fixed command as before, executed directly without a shell. */
static int query_stationary(void) {
    char *const args[] = {"./esp_status", "--get-status", NULL};
    pid_t pid, got;
    int status;
    if (atomic_load(&failed)) return 0;
    int error = posix_spawn(&pid, args[0], NULL, NULL, args, environ);
    if (error) {
        errno = error;
        perror("spawn esp_status");
        return fail("stationary CDC query");
    }
    do { got = waitpid(pid, &status, 0); } while (got < 0 && errno == EINTR);
    if (got != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        return fail("stationary CDC query");
    return 1;
}

static void *cycles(void *arg) {
    struct topology current = *(struct topology *)arg;
    for (int i = 0; i <= 3; ++i) {
        if (i) {
            struct topology absent, still;
            if (!arm("UNPLUG", i) || !event("UNPLUG", i, current) ||
                !wait_for(current, 0, &absent) || !event("REMOVED", i, absent))
                return NULL;
            /* Verify that streaming continues through a full disconnected window. */
            sleep(1);
            if (!scan(&still)) return NULL;
            if (still.esp.dev || present(current.esp) != 0) {
                fail("early insertion");
                return NULL;
            }
            if (!arm("INSERT", i) || !event("INSERT", i, absent) ||
                !wait_for(current, 1, &current) || !event("ENUM", i, current))
                return NULL;
        }
        if (!event("QUERY", i, current) || !query_stationary() || !event("REPLY", i, current))
            return NULL;
    }
    atomic_store(&finished, 1);
    return NULL;
}

static int uvc_ok(uvc_error_t result, const char *where) {
    if (result == UVC_SUCCESS) return 1;
    uvc_perror(result, where);
    return fail(where);
}

#define UVC(call) do { if (!uvc_ok((call), #call)) goto cleanup; } while (0)
#define REQUIRE(test, where) do { if (!(test)) { fail(where); goto cleanup; } } while (0)

int main(int argc, char **argv) {
    int track = argc == 2 && !strcmp(argv[1], "--track-rejects");
    if (argc != 1 && !track) {
        fprintf(stderr, "usage: concurrent [--track-rejects]\n");
        return 2;
    }
    unsigned rejected = 0;
    setbuf(stdout, NULL);
    struct topology base;
    FILE *log = NULL;
    uvc_context_t *ctx = NULL;
    uvc_device_t *dev = NULL;
    uvc_device_handle_t *handle = NULL;
    uvc_stream_handle_t *stream = NULL;
    uvc_stream_ctrl_t ctrl = {0};
    tjhandle decoder = NULL;
    static struct image frame, black;
    pthread_t worker;
    int started = 0, worker_started = 0, tail = 0, count = 0;

    if (!scan(&base)) goto cleanup;
    REQUIRE(base.cam.dev && base.hub.dev && base.esp.dev && base.cam.bus != base.hub.bus &&
            base.hub.bus == base.esp.bus && present(base.cam) == 1 && present(base.hub) == 1 &&
            present(base.esp) == 1, "expected separate camera bus and ESP on hub bus");
    log = fopen("frames.log", "wxe");
    REQUIRE(log != NULL, "use a new directory for frames.log");
    if (track) REQUIRE(fputs("TRACK_REJECTS 1\n", log) >= 0, "header");
    decoder = tjInitDecompress();
    REQUIRE(decoder != NULL, "TurboJPEG");
    UVC(uvc_init(&ctx, NULL));
    UVC(uvc_find_device(ctx, &dev, 0x1e45, 0x8022, NULL));
    REQUIRE(uvc_get_bus_number(dev) == base.cam.bus && uvc_get_device_address(dev) == base.cam.dev,
            "libuvc address");
    UVC(uvc_open(dev, &handle));
    UVC(uvc_get_stream_ctrl_format_size(handle, &ctrl, UVC_FRAME_FORMAT_MJPEG, WIDTH, HEIGHT, 30));
    UVC(uvc_stream_open_ctrl(handle, &stream, &ctrl));
    UVC(uvc_stream_start(stream, NULL, NULL, 0));
    started = 1;
    long long start = ms(), last = start;
    while (tail < SAMPLES && !atomic_load(&failed)) {
        int after_reply = atomic_load(&finished);
        uvc_frame_t *f = NULL;
        uvc_error_t rc = uvc_stream_get_frame(stream, &f, 100000);
        if (atomic_load(&failed)) break;
        REQUIRE(active_ms(start) < 150000 && ms() - last <= 1000, "stream or run timeout");
        if (rc == UVC_ERROR_TIMEOUT || (rc == UVC_SUCCESS && !f)) continue;
        UVC(rc);
        REQUIRE(f->frame_format == UVC_FRAME_FORMAT_MJPEG && f->width == WIDTH &&
                f->height == HEIGHT && f->data && f->data_bytes, "invalid MJPEG format");
        if (!decode(decoder, f->data, f->data_bytes, &frame)) {
            REQUIRE(track, "invalid MJPEG");
            /* A rejected payload cannot satisfy any liveness test. In
             * particular it never extends the last valid frame deadline. */
            REQUIRE(fprintf(log, "REJECT %u %lld %zu\n", f->sequence, ms(),
                            (size_t)f->data_bytes) >= 0, "rejection log");
            ++rejected;
            continue;
        }
        last = ms();
        if (atomic_load(&failed)) break;
        struct stats s = measure(&frame, &black);
        REQUIRE(fprintf(log, "%u %lld %u\n", f->sequence, last,
                        s.sum[0] + s.sum[1] + s.sum[2]) >= 0, "frame log");
        if (++count == SAMPLES) {
            REQUIRE(!pthread_create(&worker, NULL, cycles, &base), "start worker");
            worker_started = 1;
        }
        if (after_reply) ++tail;
    }
    if (track) REQUIRE(fprintf(log, "REJECTED %u\n", rejected) >= 0, "rejection count");

cleanup:
    /* Always release the camera before waiting for an outstanding status request.
     * Even an unsuccessful stop must not skip the remaining close operations. */
    if (started) uvc_ok(uvc_stream_stop(stream), "uvc_stream_stop(stream)");
    if (stream) uvc_stream_close(stream);
    if (handle) uvc_close(handle);
    if (dev) uvc_unref_device(dev);
    if (ctx) uvc_exit(ctx);
    if (decoder && tjDestroy(decoder)) fail("TurboJPEG close");
    if (log) {
        int error = ferror(log);
        if (fclose(log) || error) fail("frame log");
    }
    if (worker_started && pthread_join(worker, NULL)) fail("join worker");
    if (atomic_load(&failed) || !atomic_load(&finished) || tail != SAMPLES) return 1;
    if (printf("DUAL_DONE %d\n", count) < 0 ||
        fprintf(stderr, "DUAL_DONE %d\n", count) < 0 || fflush(stderr))
        return 1;
    return 0;
}
