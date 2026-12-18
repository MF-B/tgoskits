#pragma once
#include <stdint.h>
#include <stdlib.h>
#include <turbojpeg.h>

enum { WIDTH = 640, HEIGHT = 480, PIXELS = WIDTH * HEIGHT, SAMPLES = 12 };

struct image {
    uint8_t rgb[PIXELS][3];
};

static int decode(tjhandle decoder, const uint8_t *data, size_t n, struct image *out) {
    if (!data || n < 4 || data[0] != 0xff || data[1] != 0xd8)
        return 0;
    /* UVC may pad the payload after EOI. Never manufacture missing scan data. */
    while (n > 3 && (data[n-2] != 0xff || data[n-1] != 0xd9))
        --n;
    int w, h, sub, cs;
    return n >= 4 && !tjDecompressHeader3(decoder, data, n, &w, &h, &sub, &cs)
        && w == WIDTH && h == HEIGHT
        && !tjDecompress2(decoder, data, n, out->rgb[0], w, 0, h,
                          TJPF_RGB, TJFLAG_STOPONWARNING);
}

struct stats {
    unsigned sum[3];
    int changed;
};

static struct stats measure(const struct image *frame, const struct image *previous) {
    struct stats result = {0};
    for (int i = 0; i < PIXELS; ++i) {
        int diff = 0;
        for (int c = 0; c < 3; ++c) {
            int value = frame->rgb[i][c];
            result.sum[c] += value;
            diff += abs(value - previous->rgb[i][c]);
        }
        result.changed += diff > 60;
    }
    return result;
}
