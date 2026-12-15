#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <time.h>

#define CHECK(expr) do { \
    if (!(expr)) { \
        fprintf(stderr, "FAIL %d: %s (errno=%d)\n", __LINE__, #expr, errno); \
        exit(1); \
    } \
} while (0)

static void set_linger(int fd, int on, int seconds)
{
    struct linger value = {on, seconds};
    CHECK(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_LINGER, &value, sizeof(value)) == 0);
}

static void verify(int fd, int on, int seconds)
{
    struct linger value = {-1, -1};
    socklen_t len = sizeof(value);
    CHECK(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_LINGER, &value, &len) == 0);
    CHECK(len == sizeof(value) && value.l_onoff == on && value.l_linger == seconds);
}

static void options(int fd)
{
    set_linger(fd, 2, 3);
    verify(fd, 1, 3);
    struct linger value = {0, 9};
    CHECK(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_LINGER, &value, sizeof(int)) == -1
          && errno == EINVAL);
    verify(fd, 1, 3);
    socklen_t len = sizeof(int);
    CHECK(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_LINGER, &value, &len) == 0);
    CHECK(len == sizeof(int) && value.l_onoff == 1 && value.l_linger == 9);
    struct {
        struct linger value;
        int guard;
    } wide = {{0, 9}, 0x1234};
    len = sizeof(wide);
    CHECK(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_LINGER, &wide, &len) == 0);
    CHECK(len == sizeof(struct linger) && wide.guard == 0x1234);
    CHECK(wide.value.l_onoff == 1 && wide.value.l_linger == 3);
    set_linger(fd, 0, 9);
    verify(fd, 0, 3);
    puts("PASS SO_LINGER: enabled=1 seconds=3; short set rejected, get truncated; disabled=(0,3)");
}

static void transfer(int from, int to)
{
    char byte;
    CHECK(send(from, "x", 1, MSG_NOSIGNAL) == 1);
    CHECK(recv(to, &byte, 1, 0) == 1 && byte == 'x');
}

static void close_pair(int listener, struct sockaddr_in *addr, int reset, int take_error)
{
    set_linger(listener, 1, 0);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0);
    verify(client, 0, 0);
    CHECK(connect(client, (struct sockaddr *)addr, sizeof(*addr)) == 0);
    struct pollfd pending = {.fd = listener, .events = POLLIN};
    CHECK(poll(&pending, 1, 3000) == 1 && (pending.revents & POLLIN));
    // A queued child must not copy an updated listener value at accept().
    set_linger(listener, 1, 6);
    int peer = accept(listener, NULL, NULL);
    CHECK(peer >= 0);
    verify(peer, 1, 0);
    int alias = dup(peer);
    CHECK(alias >= 0);
    set_linger(alias, reset, 0);
    verify(peer, reset, 0);
    verify(listener, 1, 6);
    CHECK(close(peer) == 0);
    transfer(client, alias);
    transfer(alias, client);
    CHECK(syscall(SYS_close, alias) == 0);

    struct pollfd p = {.fd = client, .events = POLLIN};
    CHECK(poll(&p, 1, 3000) == 1);
    CHECK(p.revents & POLLIN);
    if (reset)
        CHECK(p.revents & POLLERR);
    if (take_error) {
        int error = 0;
        socklen_t len = sizeof(error);
        CHECK(getsockopt(client, SOL_SOCKET, SO_ERROR, &error, &len) == 0);
        CHECK(error == ECONNRESET);
        CHECK(getsockopt(client, SOL_SOCKET, SO_ERROR, &error, &len) == 0 && error == 0);
    }
    char byte;
    ssize_t n = recv(client, &byte, 1, 0);
    int read_error = n < 0 ? errno : 0;
    CHECK((reset && !take_error) ? (n == -1 && read_error == ECONNRESET) : n == 0);
    ssize_t sent = send(client, "y", 1, MSG_NOSIGNAL);
    int write_error = sent < 0 ? errno : 0;
    printf("linger=(%d,0) SO_ERROR_consumed=%d recv=%zd errno=%d send=%zd errno=%d\n",
           reset, take_error, n, read_error, sent, write_error);
    CHECK(reset ? (sent == -1 && write_error == EPIPE) : sent == 1);
    CHECK(close(client) == 0);
}

static int socket_error(int fd)
{
    int error = -1;
    socklen_t len = sizeof(error);
    CHECK(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_ERROR, &error, &len) == 0);
    CHECK(len == sizeof(error));
    return error;
}

enum reset_reader { RECV_FIRST, ERROR_FIRST, SEND_FIRST };

static void queued_reset(int listener, struct sockaddr_in *addr, enum reset_reader first)
{
    set_linger(listener, 1, 0);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0);
    CHECK(connect(client, (struct sockaddr *)addr, sizeof(*addr)) == 0);
    int peer = accept(listener, NULL, NULL);
    CHECK(peer >= 0);
    char byte;
    CHECK(send(peer, "q", 1, MSG_NOSIGNAL) == 1);
    // Prove that the byte has arrived but leave it queued across the RST.
    CHECK(recv(client, &byte, 1, MSG_PEEK) == 1 && byte == 'q');
    CHECK(syscall(SYS_close, peer) == 0);

    // Wait for termination, not POLLIN, which is already true.
    struct pollfd p = {.fd = client, .events = POLLRDHUP};
    CHECK(poll(&p, 1, 3000) == 1);
    CHECK((p.revents & (POLLERR | POLLHUP)) == (POLLERR | POLLHUP));
    if (first == ERROR_FIRST)
        CHECK(socket_error(client) == ECONNRESET);
    if (first == SEND_FIRST)
        CHECK(send(client, "s", 1, MSG_NOSIGNAL) == -1 && errno == ECONNRESET);
    CHECK(recv(client, &byte, 1, 0) == 1 && byte == 'q');
    if (first == RECV_FIRST)
        CHECK(recv(client, &byte, 1, 0) == -1 && errno == ECONNRESET);
    CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLHUP) && !(p.revents & POLLERR));
    CHECK(socket_error(client) == 0);
    CHECK(recv(client, &byte, 1, 0) == 0);
    CHECK(send(client, "s", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE);
    CHECK(close(client) == 0);
    printf("PASS queued byte + RST: consumed once by %s\n",
           first == RECV_FIRST ? "recv" : first == ERROR_FIRST ? "SO_ERROR" : "send");
}

static long long now_ms(void)
{
    struct timespec t;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

struct closer {
    int fd;
    pthread_barrier_t *gate;
    long long elapsed;
};

static void *close_alias(void *arg)
{
    struct closer *c = arg;
    int status = pthread_barrier_wait(c->gate);
    CHECK(status == 0 || status == PTHREAD_BARRIER_SERIAL_THREAD);
    long long start = now_ms();
    CHECK(syscall(SYS_close, c->fd) == 0);
    c->elapsed = now_ms() - start;
    return NULL;
}

// Both tasks start with a valid descriptor. Only the final reference waits.
static long long close_both(int fd)
{
    pthread_barrier_t gate;
    CHECK(pthread_barrier_init(&gate, NULL, 2) == 0);
    struct closer a = {.fd = fd, .gate = &gate};
    struct closer b = {.fd = dup(fd), .gate = &gate};
    CHECK(b.fd >= 0);
    pthread_t task;
    CHECK(pthread_create(&task, NULL, close_alias, &b) == 0);
    close_alias(&a);
    CHECK(pthread_join(task, NULL) == 0);
    CHECK(pthread_barrier_destroy(&gate) == 0);
    printf("concurrent close_ms=%lld,%lld\n", a.elapsed, b.elapsed);
    CHECK((a.elapsed >= 900) != (b.elapsed >= 900));
    return a.elapsed > b.elapsed ? a.elapsed : b.elapsed;
}

static void positive_linger(int listener, struct sockaddr_in *addr, int backpressure)
{
    set_linger(listener, 1, 1);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0);
    CHECK(connect(client, (struct sockaddr *)addr, sizeof(*addr)) == 0);
    int peer = accept(listener, NULL, NULL);
    CHECK(peer >= 0);
    verify(peer, 1, 1);
    transfer(peer, client);
    static char data[32768];
    size_t queued = 0;
    if (backpressure) {
        // Wait for both the send queue and the peer window to fill.
        struct pollfd out = {.fd = peer, .events = POLLOUT};
        for (;;) {
            ssize_t n = send(peer, data, sizeof(data), MSG_NOSIGNAL | MSG_DONTWAIT);
            if (n > 0) {
                queued += (size_t)n;
                CHECK(queued < 32 * 1024 * 1024);
                continue;
            }
            CHECK(n == -1 && errno == EAGAIN);
            int ready = poll(&out, 1, 150);
            CHECK(ready >= 0);
            if (!ready)
                break;
        }
        CHECK(queued > 0);
    }
    long long elapsed;
    if (backpressure) {
        elapsed = close_both(peer);
    } else {
        long long start = now_ms();
        CHECK(syscall(SYS_close, peer) == 0);
        elapsed = now_ms() - start;
    }
    printf("linger=(1,1) queued=%zu close_ms=%lld\n", queued, elapsed);
    CHECK(backpressure ? (elapsed >= 900 && elapsed < 4000) : elapsed < 900);
    // Expiry ends the wait, not the transfer. Reopening the window must
    // deliver every byte and an orderly EOF.
    size_t received = 0;
    for (;;) {
        struct pollfd in = {.fd = client, .events = POLLIN};
        CHECK(poll(&in, 1, 5000) == 1);
        ssize_t n = recv(client, data, sizeof(data), 0);
        CHECK(n >= 0);
        if (!n)
            break;
        received += (size_t)n;
    }
    CHECK(received == queued);
    CHECK(close(client) == 0);
}

static void zero_linger_backpressure(int listener, struct sockaddr_in *addr)
{
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0);
    CHECK(connect(client, (struct sockaddr *)addr, sizeof(*addr)) == 0);
    int peer = accept(listener, NULL, NULL);
    CHECK(peer >= 0);
    set_linger(peer, 1, 0);
    verify(peer, 1, 0);

    // Fill the peer's send queue and the receive window without reading.
    static char data[32768];
    size_t queued = 0;
    struct pollfd out = {.fd = peer, .events = POLLOUT};
    for (;;) {
        ssize_t n = send(peer, data, sizeof(data), MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) {
            queued += (size_t)n;
            CHECK(queued < 32 * 1024 * 1024);
            continue;
        }
        CHECK(n == -1 && errno == EAGAIN);
        int ready = poll(&out, 1, 150);
        CHECK(ready >= 0);
        if (!ready)
            break;
    }
    CHECK(queued > 0);
    CHECK(syscall(SYS_close, peer) == 0);

    // Resume reading: buffered bytes may be returned first, but the terminal
    // result must be the reset queued by the zero-linger close.
    size_t received = 0;
    ssize_t n = 0;
    int read_error = 0;
    for (;;) {
        struct pollfd in = {.fd = client, .events = POLLIN};
        CHECK(poll(&in, 1, 3000) == 1);
        n = recv(client, data, sizeof(data), 0);
        if (n > 0) {
            received += (size_t)n;
            CHECK(received < 32 * 1024 * 1024);
            continue;
        }
        if (n < 0)
            read_error = errno;
        break;
    }
    printf("PASS backpressure zero-linger: queued=%zu drained=%zu recv=%zd errno=%d\n",
           queued, received, n, read_error);
    CHECK(n == -1 && read_error == ECONNRESET);
    CHECK(close(client) == 0);
}

static int tcp_state(int fd)
{
    struct tcp_info info;
    socklen_t len = sizeof(info);
    memset(&info, 0, sizeof(info));
    CHECK(getsockopt(fd, IPPROTO_TCP, TCP_INFO, &info, &len) == 0);
    CHECK(len >= sizeof(info.tcpi_state));
    return info.tcpi_state;
}

static void normal_fin_buffered(int listener, struct sockaddr_in *addr)
{
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0);
    CHECK(connect(client, (struct sockaddr *)addr, sizeof(*addr)) == 0);
    int peer = accept(listener, NULL, NULL);
    CHECK(peer >= 0);
    // The listener may still carry SO_LINGER from the earlier cases.
    set_linger(peer, 0, 0);
    verify(peer, 0, 0);
    static const char payload[] = "final-data-before-normal-FIN";
    const size_t payload_len = sizeof(payload) - 1;
    CHECK(send(peer, payload, payload_len, MSG_NOSIGNAL) == (ssize_t)payload_len);
    CHECK(syscall(SYS_close, peer) == 0);
    // Wait for the peer's FIN to arrive without consuming the unread payload.
    struct timespec pause = {.tv_sec = 0, .tv_nsec = 10 * 1000 * 1000};
    for (int attempt = 0; attempt < 300; attempt++) {
        if (tcp_state(client) == TCP_CLOSE_WAIT)
            break;
        CHECK(nanosleep(&pause, NULL) == 0);
    }
    CHECK(tcp_state(client) == TCP_CLOSE_WAIT);

    struct pollfd p = {.fd = client, .events = POLLIN};
    CHECK(poll(&p, 1, 3000) == 1);
    CHECK(p.revents == POLLIN);

    int error = -1;
    socklen_t len = sizeof(error);
    CHECK(getsockopt(client, SOL_SOCKET, SO_ERROR, &error, &len) == 0);
    CHECK(error == 0);

    char data[64];
    size_t received = 0;
    for (;;) {
        ssize_t n = recv(client, data, sizeof(data), 0);
        if (n > 0) {
            CHECK(received + (size_t)n <= payload_len);
            CHECK(memcmp(data, payload + received, (size_t)n) == 0);
            received += (size_t)n;
            continue;
        }
        CHECK(n == 0);
        break;
    }
    CHECK(received == payload_len);
    printf("PASS buffered data before FIN: state=TCP_CLOSE_WAIT poll=0x%x SO_ERROR=0 recv=%zu EOF\n",
           p.revents, received);
    CHECK(close(client) == 0);
}

int main(void)
{
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(listener >= 0);
    setbuf(stdout, NULL);
    options(listener);
    struct sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    socklen_t len = sizeof(addr);
    CHECK(bind(listener, (struct sockaddr *)&addr, len) == 0);
    CHECK(getsockname(listener, (struct sockaddr *)&addr, &len) == 0);
    CHECK(listen(listener, 1) == 0);
    close_pair(listener, &addr, 0, 0);
    close_pair(listener, &addr, 1, 0);
    close_pair(listener, &addr, 1, 1);
    positive_linger(listener, &addr, 0);
    positive_linger(listener, &addr, 1);
    queued_reset(listener, &addr, RECV_FIRST);
    queued_reset(listener, &addr, ERROR_FIRST);
    queued_reset(listener, &addr, SEND_FIRST);
    zero_linger_backpressure(listener, &addr);
    normal_fin_buffered(listener, &addr);
    CHECK(close(listener) == 0);
    puts("PASS TCP SO_LINGER");
    return 0;
}
