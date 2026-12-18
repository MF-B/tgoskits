/* Read-only instrumentation for the bundled libuvc 0.0.6. No control transfers
 * are added or changed. The transfer callback forwards each buffer exactly once. */
#include <libusb.h>
#include <stdatomic.h>

static struct {
    unsigned have_set, have_get, have_commit;
    unsigned format, frame, interval, alt, iface;
    unsigned endpoint, iso, packet_size, packets_per_transfer, first_submit;
    atomic_uint xfers, packets, empty, xfer_errors, packet_errors, header_errors, error_bits;
    atomic_uint raw_urbs, raw_errors;
    atomic_int stopped;
} usb;

static long long ms(void);
#include "order.h"

/* Called in the temporary Linux usbfs build just before mapping individual
 * statuses to LIBUSB_TRANSFER_ERROR. -EXDEV, -EPROTO and -EIO collapse to 1. */
void raw_iso_observer(int i, int n, int status, unsigned used, unsigned length, int urb_status) {
    if (atomic_load(&usb.stopped)) return;
    if (!i) ++usb.raw_urbs;
    if (status || (!i && urb_status)) {
        ++usb.raw_errors;
        fprintf(stderr, "RAW_ISO %lld %u %d %d %d %u %u %d\n", ms(),
                atomic_load(&usb.raw_urbs), i, n, status, used, length, urb_status);
    }
}

extern int __real_libusb_control_transfer(libusb_device_handle *, uint8_t, uint8_t,
                                         uint16_t, uint16_t, unsigned char *, uint16_t,
                                         unsigned int);
int __wrap_libusb_control_transfer(libusb_device_handle *h, uint8_t type, uint8_t request,
                                   uint16_t val, uint16_t index, unsigned char *bytes,
                                   uint16_t len, unsigned int timeout) {
    int n = __real_libusb_control_transfer(h, type, request, val, index, bytes, len, timeout);
    if (len >= 26 && (val == 0x0100 || val == 0x0200) &&
        ((type == 0x21 && request == 1) || (type == 0xa1 && request == 0x81))) {
        unsigned dt = n == len ? (unsigned)bytes[4] + ((unsigned)bytes[5] << 8)
                    + ((unsigned)bytes[6] << 16) + ((unsigned)bytes[7] << 24) : 0;
        unsigned fmt = n == len ? bytes[2] : 0;
        unsigned frm = n == len ? bytes[3] : 0;
        const char *cmd = val == 0x0200 ? "COMMIT_SET" : request == 1 ? "PROBE_SET" : "PROBE_GET";
        printf("CTRL %s %u %u %u %u %d %u\n", cmd, index, fmt, frm, dt, n, len);
        if (val == 0x0100 && request == 1) {
            usb.have_set = n == len && dt > 0;
            usb.iface = index;
            usb.format = fmt;
            usb.frame = frm;
            usb.interval = dt;
        } else {
            int match = n == len && usb.have_set && index == usb.iface &&
                        fmt == usb.format && frm == usb.frame && dt == usb.interval;
            if (val == 0x0100 && request == 0x81) usb.have_get = match;
            if (val == 0x0200 && request == 1) usb.have_commit = match && usb.have_get;
        }
    }
    return n;
}

extern int __real_libusb_set_interface_alt_setting(libusb_device_handle *, int, int);
int __wrap_libusb_set_interface_alt_setting(libusb_device_handle *h, int iface, int alt) {
    int rc = __real_libusb_set_interface_alt_setting(h, iface, alt);
    if (!rc && alt > 0 && iface == (int)usb.iface) usb.alt = (unsigned)alt;
    return rc;
}

static void inspect_payload(const unsigned char *p, unsigned n, unsigned xfer, int pkt) {
    if (!n) {
        ++usb.empty;
        return;
    }
    if (n < 2 || p[0] < 2 || p[0] > n) {
        ++usb.header_errors;
        fprintf(stderr, "HEADER_ERROR %lld %u %d %u %u\n", ms(), xfer, pkt, n, (unsigned)p[0]);
        return;
    }
    if (p[1] & 0x40) {
        ++usb.error_bits;
        fprintf(stderr, "UVC_ERR_BIT %lld %u %d %u %u\n", ms(), xfer, pkt, n, (unsigned)p[1]);
    }
}

extern void LIBUSB_CALL _uvc_stream_callback(struct libusb_transfer *);
static void LIBUSB_CALL watch_callback(struct libusb_transfer *t) {
    if (!atomic_load(&usb.stopped)) {
        unsigned serial = ++usb.xfers;
        order_complete(t, serial);
        if (t->status != LIBUSB_TRANSFER_COMPLETED) {
            ++usb.xfer_errors;
            fprintf(stderr, "XFER_ERROR %lld %u %d\n", ms(), serial, t->status);
        } else if (t->num_iso_packets > 0) {
            usb.packets += t->num_iso_packets;
            for (int i = 0; i < t->num_iso_packets; i++) {
                const struct libusb_iso_packet_descriptor *q = &t->iso_packet_desc[i];
                if (q->status || q->actual_length > q->length) {
                    ++usb.packet_errors;
                    fprintf(stderr, "ISO_ERROR %lld %u %d %d %u %u\n", ms(), serial, i,
                            q->status, q->actual_length, q->length);
                } else {
                    inspect_payload(libusb_get_iso_packet_buffer_simple(t, i), q->actual_length,
                                    serial, i);
                }
            }
        } else {
            ++usb.packets;
            inspect_payload(t->buffer, (unsigned)t->actual_length, serial, 0);
        }
    }
    _uvc_stream_callback(t);
}

extern int __real_libusb_submit_transfer(struct libusb_transfer *);
int __wrap_libusb_submit_transfer(struct libusb_transfer *t) {
    int stream = t->callback == _uvc_stream_callback || t->callback == watch_callback;
    if (stream) {
        if (t->callback == _uvc_stream_callback) {
            if (!usb.first_submit) {
                usb.first_submit = 1;
                usb.endpoint = t->endpoint;
                usb.iso = t->num_iso_packets > 0;
                usb.packets_per_transfer = t->num_iso_packets;
                usb.packet_size = usb.iso ? t->iso_packet_desc[0].length : (unsigned)t->length;
            }
            t->callback = watch_callback;
        }
    }
    int monitoring = stream && !atomic_load(&usb.stopped);
    if (monitoring) order_begin(t);
    int rc = __real_libusb_submit_transfer(t);
    if (monitoring) --order.submitting;
    if (stream && rc && !atomic_load(&usb.stopped)) {
        ++usb.xfer_errors;
        fprintf(stderr, "SUBMIT_ERROR %lld %d\n", ms(), rc);
    }
    return rc;
}
