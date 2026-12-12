#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static int fails = 0;

struct accept_ctx {
    int fd;
    atomic_int done;
    int rc;
    int err;
};

static void sleep_ms(long ms)
{
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    while (nanosleep(&ts, &ts) == -1 && errno == EINTR) {
    }
}

static void *accept_worker(void *arg)
{
    struct accept_ctx *ctx = (struct accept_ctx *)arg;
    errno = 0;
    ctx->rc = accept(ctx->fd, NULL, NULL);
    ctx->err = errno;
    atomic_store_explicit(&ctx->done, 1, memory_order_release);
    return NULL;
}

static int wait_accept_done(struct accept_ctx *ctx, int timeout_ms)
{
    for (int elapsed = 0; elapsed < timeout_ms; elapsed += 10) {
        if (atomic_load_explicit(&ctx->done, memory_order_acquire) != 0)
            return 1;
        sleep_ms(10);
    }
    return atomic_load_explicit(&ctx->done, memory_order_acquire) != 0;
}

static void make_unix_addr(struct sockaddr_un *sa, const char *tag)
{
    memset(sa, 0, sizeof(*sa));
    sa->sun_family = AF_UNIX;
    snprintf(sa->sun_path, sizeof(sa->sun_path),
             "/tmp/listener-shutdown-%ld-%s.sock", (long)getpid(), tag);
    unlink(sa->sun_path);
}

static void test_unix_shutdown_stops_listener(int how, const char *name,
                                              short expected_revents,
                                              short forbidden_revents)
{
    struct sockaddr_un addr;
    make_unix_addr(&addr, name);

    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s < 0) {
        printf("  FAIL: AF_UNIX %s socket() failed (errno=%d)\n", name, errno);
        fails++;
        return;
    }
    if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(s, 8) != 0) {
        printf("  FAIL: AF_UNIX %s bind/listen failed (errno=%d)\n", name, errno);
        fails++;
        close(s);
        unlink(addr.sun_path);
        return;
    }

    struct accept_ctx ctx = { .fd = s, .done = 0, .rc = -99, .err = 0 };
    pthread_t thr;
    if (pthread_create(&thr, NULL, accept_worker, &ctx) != 0) {
        printf("  FAIL: AF_UNIX %s pthread_create failed\n", name);
        fails++;
        close(s);
        unlink(addr.sun_path);
        return;
    }

    sleep_ms(50);
    if (shutdown(s, how) != 0) {
        printf("  FAIL: AF_UNIX %s shutdown() failed (errno=%d: %s)\n",
               name, errno, strerror(errno));
        fails++;
    }

    if (!wait_accept_done(&ctx, 1500)) {
        printf("  FAIL: AF_UNIX %s blocked accept() hung after shutdown()\n", name);
        fflush(stdout);
        unlink(addr.sun_path);
        _exit(1);
    }
    pthread_join(thr, NULL);

    if (ctx.rc != -1 || ctx.err != EINVAL) {
        printf("  FAIL: AF_UNIX %s accept() returned rc=%d err=%d (%s), expected -1/EINVAL\n",
               name, ctx.rc, ctx.err, strerror(ctx.err));
        fails++;
    } else {
        printf("  PASS: AF_UNIX %s woke blocked accept() with -1/EINVAL\n", name);
    }

    struct pollfd pfd = { .fd = s, .events = POLLIN | POLLOUT | POLLRDHUP, .revents = 0 };
    int prc = poll(&pfd, 1, 0);
    if (prc != 1 || (pfd.revents & expected_revents) != expected_revents ||
        (pfd.revents & forbidden_revents) != 0) {
        printf("  FAIL: AF_UNIX %s poll() prc=%d revents=0x%x (expected bits 0x%x, forbidden 0x%x)\n",
               name, prc, pfd.revents, expected_revents, forbidden_revents);
        fails++;
    } else {
        printf("  PASS: AF_UNIX %s poll() revents=0x%x\n", name, pfd.revents);
    }

    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    if (c >= 0) {
        errno = 0;
        int crc = connect(c, (struct sockaddr *)&addr, sizeof(addr));
        int cerr = errno;
        if (crc != -1 || cerr != ECONNREFUSED) {
            printf("  FAIL: AF_UNIX %s post-shutdown connect() got rc=%d err=%d (%s), expected ECONNREFUSED\n",
                   name, crc, cerr, strerror(cerr));
            if (crc == 0) {
                /* keep cleanup clean */
            }
            fails++;
        } else {
            printf("  PASS: AF_UNIX %s post-shutdown connect() failed with ECONNREFUSED\n", name);
        }
        close(c);
    } else {
        printf("  FAIL: AF_UNIX %s client socket() failed\n", name);
        fails++;
    }

    close(s);
    unlink(addr.sun_path);
}

static void test_unix_queued_before_shut_rd(void)
{
    struct sockaddr_un addr;
    make_unix_addr(&addr, "queued_rd");

    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s < 0 || c < 0) {
        printf("  FAIL: queued_before_SHUT_RD socket() failed\n");
        fails++;
        if (s >= 0) close(s);
        if (c >= 0) close(c);
        return;
    }

    if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        listen(s, 8) != 0 ||
        connect(c, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        shutdown(s, SHUT_RD) != 0) {
        printf("  FAIL: queued_before_SHUT_RD setup failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        goto out;
    }

    int a1 = accept(s, NULL, NULL);
    if (a1 < 0) {
        printf("  FAIL: queued_before_SHUT_RD first accept() failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
    } else {
        close(a1);
        errno = 0;
        int a2 = accept(s, NULL, NULL);
        int e2 = errno;
        if (a2 != -1 || e2 != EINVAL) {
            printf("  FAIL: queued_before_SHUT_RD second accept() got %d/err=%d, expected -1/EINVAL\n",
                   a2, e2);
            if (a2 >= 0) close(a2);
            fails++;
        } else {
            printf("  PASS: 3. AF_UNIX SHUT_RD drained queued conn then returned -1/EINVAL\n");
        }
    }

out:
    close(c);
    close(s);
    unlink(addr.sun_path);
}

static void test_unix_shut_wr_keeps_listener_alive(void)
{
    struct sockaddr_un addr;
    make_unix_addr(&addr, "shut_wr");

    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s < 0 || bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(s, 8) != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR setup failed (errno=%d)\n", errno);
        fails++;
        if (s >= 0) close(s);
        unlink(addr.sun_path);
        return;
    }

    struct accept_ctx ctx = { .fd = s, .done = 0, .rc = -99, .err = 0 };
    pthread_t thr;
    if (pthread_create(&thr, NULL, accept_worker, &ctx) != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR pthread_create failed\n");
        fails++;
        close(s);
        unlink(addr.sun_path);
        return;
    }

    sleep_ms(50);
    if (shutdown(s, SHUT_WR) != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR shutdown() failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
    }

    struct pollfd pfd = { .fd = s, .events = POLLIN | POLLOUT | POLLRDHUP, .revents = 0 };
    int prc = poll(&pfd, 1, 0);
    if (prc != 0 || pfd.revents != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR poll() got prc=%d revents=0x%x, expected 0\n",
               prc, pfd.revents);
        fails++;
    }

    sleep_ms(30);
    if (atomic_load_explicit(&ctx.done, memory_order_acquire) != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR unexpectedly woke accept() (rc=%d err=%d)\n",
               ctx.rc, ctx.err);
        fails++;
        pthread_join(thr, NULL);
        if (ctx.rc >= 0) close(ctx.rc);
        close(s);
        unlink(addr.sun_path);
        return;
    }

    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    if (c < 0 || connect(c, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        printf("  FAIL: AF_UNIX SHUT_WR client connect() failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        if (c >= 0) close(c);
        shutdown(s, SHUT_RD);
        if (wait_accept_done(&ctx, 1500)) {
            pthread_join(thr, NULL);
        }
        close(s);
        unlink(addr.sun_path);
        return;
    }

    if (!wait_accept_done(&ctx, 1500)) {
        printf("  FAIL: AF_UNIX SHUT_WR accept() did not wake for client connect\n");
        fflush(stdout);
        close(c);
        unlink(addr.sun_path);
        _exit(1);
    }
    pthread_join(thr, NULL);
    if (ctx.rc < 0) {
        printf("  FAIL: AF_UNIX SHUT_WR accept() returned error rc=%d err=%d\n", ctx.rc, ctx.err);
        fails++;
    } else {
        printf("  PASS: 4. AF_UNIX SHUT_WR kept listener alive (poll=0, connect+accept succeeded)\n");
        close(ctx.rc);
    }

    close(c);
    close(s);
    unlink(addr.sun_path);
}

static void test_tcp_listener_shutdown(int family, const char *fname, int how, const char *hname,
                                       int expect_alive)
{
    int s = socket(family, SOCK_STREAM, 0);
    if (s < 0) {
        printf("  FAIL: %s %s socket() failed (errno=%d)\n", fname, hname, errno);
        fails++;
        return;
    }
    int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));

    struct sockaddr_storage sa;
    socklen_t salen = 0;
    memset(&sa, 0, sizeof(sa));
    if (family == AF_INET) {
        struct sockaddr_in *in = (struct sockaddr_in *)&sa;
        in->sin_family = AF_INET;
        in->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        salen = sizeof(*in);
    } else {
        struct sockaddr_in6 *in6 = (struct sockaddr_in6 *)&sa;
        in6->sin6_family = AF_INET6;
        in6->sin6_addr = in6addr_loopback;
        salen = sizeof(*in6);
    }

    if (bind(s, (struct sockaddr *)&sa, salen) != 0 ||
        listen(s, 8) != 0 ||
        getsockname(s, (struct sockaddr *)&sa, &salen) != 0) {
        printf("  FAIL: %s %s bind/listen/getsockname failed (errno=%d: %s)\n",
               fname, hname, errno, strerror(errno));
        fails++;
        close(s);
        return;
    }

    struct accept_ctx ctx = { .fd = s, .done = 0, .rc = -99, .err = 0 };
    pthread_t thr;
    if (pthread_create(&thr, NULL, accept_worker, &ctx) != 0) {
        printf("  FAIL: %s %s pthread_create failed\n", fname, hname);
        fails++;
        close(s);
        return;
    }

    sleep_ms(50);
    if (shutdown(s, how) != 0) {
        printf("  FAIL: %s %s shutdown() failed (errno=%d: %s)\n",
               fname, hname, errno, strerror(errno));
        fails++;
    }

    if (!expect_alive) {
        if (!wait_accept_done(&ctx, 1500)) {
            printf("  FAIL: %s %s blocked accept() hung after shutdown()\n", fname, hname);
            fflush(stdout);
            _exit(1);
        }
        pthread_join(thr, NULL);
        if (ctx.rc != -1 || ctx.err != EINVAL) {
            printf("  FAIL: %s %s accept() returned rc=%d err=%d (%s), expected -1/EINVAL\n",
                   fname, hname, ctx.rc, ctx.err, strerror(ctx.err));
            fails++;
        } else {
            printf("  PASS: 5. %s %s woke blocked accept() with -1/EINVAL\n", fname, hname);
        }
    } else {
        sleep_ms(30);
        if (atomic_load_explicit(&ctx.done, memory_order_acquire) != 0) {
            printf("  FAIL: %s %s unexpectedly killed listener (accept rc=%d err=%d)\n",
                   fname, hname, ctx.rc, ctx.err);
            fails++;
            pthread_join(thr, NULL);
            if (ctx.rc >= 0) close(ctx.rc);
            close(s);
            return;
        }
        int c = socket(family, SOCK_STREAM, 0);
        if (c < 0 || connect(c, (struct sockaddr *)&sa, salen) != 0) {
            printf("  FAIL: %s %s post-SHUT_WR connect() failed (errno=%d: %s)\n",
                   fname, hname, errno, strerror(errno));
            fails++;
            if (c >= 0) close(c);
            shutdown(s, SHUT_RD);
            if (wait_accept_done(&ctx, 1500)) {
                pthread_join(thr, NULL);
            }
            close(s);
            return;
        }
        if (!wait_accept_done(&ctx, 1500)) {
            printf("  FAIL: %s %s accept() did not wake for client connect\n", fname, hname);
            fflush(stdout);
            close(c);
            _exit(1);
        }
        pthread_join(thr, NULL);
        if (ctx.rc < 0) {
            printf("  FAIL: %s %s accept() after SHUT_WR failed rc=%d err=%d\n",
                   fname, hname, ctx.rc, ctx.err);
            fails++;
        } else {
            printf("  PASS: 5. %s %s kept listener alive and accepted connection\n", fname, hname);
            close(ctx.rc);
        }
        close(c);
    }

    close(s);
}

int main(void)
{
    printf("TEST listener-shutdown\n");

    test_unix_shutdown_stops_listener(SHUT_RDWR, "shut_rdwr", POLLIN | POLLHUP | POLLRDHUP, 0);
    test_unix_shutdown_stops_listener(SHUT_RD, "shut_rd", POLLIN | POLLRDHUP, POLLHUP);
    test_unix_queued_before_shut_rd();
    test_unix_shut_wr_keeps_listener_alive();

    test_tcp_listener_shutdown(AF_INET, "AF_INET", SHUT_RDWR, "SHUT_RDWR", 0);
    test_tcp_listener_shutdown(AF_INET, "AF_INET", SHUT_RD, "SHUT_RD", 0);
    test_tcp_listener_shutdown(AF_INET, "AF_INET", SHUT_WR, "SHUT_WR", 1);

    test_tcp_listener_shutdown(AF_INET6, "AF_INET6", SHUT_RDWR, "SHUT_RDWR", 0);
    test_tcp_listener_shutdown(AF_INET6, "AF_INET6", SHUT_RD, "SHUT_RD", 0);
    test_tcp_listener_shutdown(AF_INET6, "AF_INET6", SHUT_WR, "SHUT_WR", 1);

    printf("RESULT listener-shutdown fails=%d\n", fails);
    return fails == 0 ? 0 : 1;
}
