/* Passive observation only. The addresses are never logged. A submit ordinal
 * denotes entry to libusb_submit_transfer, not the device's hardware order. */
#include <stdint.h>

enum { MAX_IDS = 128, MAX_TRANSITIONS = 32768 };
static struct {
    atomic_uintptr_t ids[MAX_IDS];
    atomic_uint submit_id[MAX_IDS];
    atomic_uint submitted, submitting, overlaps, previous, transitions, lost;
    struct {
        long long ms;
        unsigned cb, slot, submit, prev;
    } rows[MAX_TRANSITIONS];
} order;

static unsigned stream_slot(struct libusb_transfer *t, int create) {
    uintptr_t target = (uintptr_t)t;
    for (unsigned j = 0; j < MAX_IDS; ++j) {
        uintptr_t id = atomic_load(&order.ids[j]);
        if (id == target) return j;
        if (create && !id && atomic_compare_exchange_strong(&order.ids[j], &id, target)) return j;
    }
    ++order.lost;
    return MAX_IDS;
}

static void order_begin(struct libusb_transfer *t) {
    if (atomic_fetch_add(&order.submitting, 1)) ++order.overlaps;
    unsigned pos = stream_slot(t, 1);
    unsigned serial = ++order.submitted;
    if (pos < MAX_IDS) atomic_store(&order.submit_id[pos], serial);
}

static void order_complete(struct libusb_transfer *t, unsigned cb) {
    unsigned pos = stream_slot(t, 0);
    unsigned seq = pos < MAX_IDS ? atomic_load(&order.submit_id[pos]) : 0;
    unsigned prev = atomic_exchange(&order.previous, seq);
    if (seq != prev + 1) {
        unsigned at = atomic_fetch_add(&order.transitions, 1);
        if (at >= MAX_TRANSITIONS) { ++order.lost; return; }
        order.rows[at].ms = ms();
        order.rows[at].cb = cb;
        order.rows[at].slot = pos;
        order.rows[at].submit = seq;
        order.rows[at].prev = prev;
    }
}

static int save_order(void) {
    FILE *fp = fopen("order.txt", "wx");
    if (!fp) return 1;
    unsigned count = order.transitions;
    fprintf(fp, "ORDER_STATS %u %u %u %u %u\n", atomic_load(&order.submitted),
            atomic_load(&usb.xfers), count, atomic_load(&order.overlaps), atomic_load(&order.lost));
    for (unsigned j = 0; j < count && j < MAX_TRANSITIONS; ++j)
        fprintf(fp, "JUMP %lld %u %u %u %u\n", order.rows[j].ms, order.rows[j].cb,
                order.rows[j].slot, order.rows[j].submit, order.rows[j].prev);
    int error = ferror(fp);
    return fclose(fp) || error || order.lost;
}
