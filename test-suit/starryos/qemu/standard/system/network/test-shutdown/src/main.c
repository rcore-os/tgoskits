#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <poll.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_full_hangup(int fd)
{
    struct pollfd pfd = { .fd = fd, .events = POLLIN | POLLOUT | POLLRDHUP };
    CHECK_RET(poll(&pfd, 1, 0), 1, "full shutdown is immediately pollable");
    CHECK_RET(pfd.revents, POLLIN | POLLOUT | POLLHUP | POLLRDHUP,
              "full shutdown reports EOF, writable and hangup");

    pfd.events = POLLIN | POLLOUT;
    CHECK_RET(poll(&pfd, 1, 0), 1, "poll without POLLRDHUP still returns");
    CHECK_RET(pfd.revents, POLLIN | POLLOUT | POLLHUP,
              "POLLHUP is unconditional but POLLRDHUP is not");
}

static int readiness(int fd)
{
    struct pollfd p = { .fd = fd, .events = POLLIN | POLLOUT | POLLRDHUP };
    return poll(&p, 1, 0) < 0 ? -1 : p.revents;
}

static void check_half_close(int how)
{
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) < 0) {
        CHECK(0, "socketpair for mirrored shutdown");
        return;
    }
    int writer = sv[how == SHUT_RD], reader = sv[how == SHUT_WR];
    char c;
    CHECK_RET(shutdown(sv[0], how), 0, "close one direction");
    CHECK_RET(readiness(writer), POLLOUT, "closed TX remains pollable");
    CHECK_RET(readiness(reader), POLLIN | POLLOUT | POLLRDHUP, "closed RX reports EOF");
    CHECK_ERR(send(writer, "x", 1, MSG_NOSIGNAL), EPIPE, "closed TX rejects send");
    CHECK_RET(recv(reader, &c, 1, 0), 0, "closed RX returns EOF");
    CHECK_ERR(recv(writer, &c, 1, 0), EAGAIN, "reverse RX remains open");
    CHECK_RET(send(reader, "y", 1, MSG_NOSIGNAL), 1, "reverse TX remains open");
    CHECK_RET(shutdown(sv[1], how), 0, "peer closes the reverse direction");
    check_full_hangup(writer);
    check_full_hangup(reader);
    CHECK_ERR(send(reader, "z", 1, MSG_NOSIGNAL), EPIPE, "reverse TX now closed");
    CHECK(recv(writer, &c, 1, 0) == 1 && c == 'y', "queued data survives hangup");
    CHECK_RET(recv(writer, &c, 1, 0), 0, "EOF after queued data");
    close(sv[0]);
    close(sv[1]);
}

static void check_backpressure(void)
{
    int sv[2];
    char buf[4096] = {0};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) < 0) {
        CHECK(0, "socketpair for backpressure");
        return;
    }
    int sent = 0, received = 0;
    ssize_t n;
    while (sent < 4 * 1024 * 1024 && (n = send(sv[0], buf, sizeof(buf), MSG_NOSIGNAL)) > 0)
        sent += n;
    CHECK(sent > 0 && errno == EAGAIN, "fill send buffer");
    CHECK_RET(shutdown(sv[0], SHUT_RDWR), 0, "full shutdown under backpressure");
    CHECK_RET(readiness(sv[0]), POLLIN | POLLHUP | POLLRDHUP, "full buffer suppresses OUT");
    CHECK_ERR(send(sv[0], buf, 1, MSG_NOSIGNAL), EPIPE, "EPIPE takes precedence over EAGAIN");
    while ((n = recv(sv[1], buf, sizeof(buf), 0)) > 0)
        received += n;
    CHECK(received == sent && n == 0, "drain all queued bytes before EOF");
    check_full_hangup(sv[0]);
    close(sv[0]);
    close(sv[1]);
}

static void check_waiting_epoll(void)
{
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) < 0) {
        CHECK(0, "socketpair for blocking epoll");
        return;
    }
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = 0 };
    CHECK_RET(shutdown(sv[0], SHUT_WR), 0, "first writer closes");
    CHECK_RET(epoll_ctl(ep, EPOLL_CTL_ADD, sv[0], &ev), 0, "register HUP-only interest");
    CHECK_RET(epoll_wait(ep, &ev, 1, 0), 0, "half shutdown keeps waiter quiet");
    pid_t child = fork();
    if (child == 0) {
        usleep(50000);
        _exit(shutdown(sv[1], SHUT_WR) != 0);
    }
    CHECK(child > 0, "start delayed peer shutdown");
    if (child > 0) {
        int status;
        CHECK_RET(epoll_wait(ep, &ev, 1, 2000), 1, "second writer wakes blocking epoll");
        CHECK_RET(ev.events, EPOLLHUP, "only implicit HUP delivered");
        CHECK(waitpid(child, &status, 0) == child && status == 0, "peer shutdown completed");
    }
    close(ep);
    close(sv[0]);
    close(sv[1]);
}

static void check_listener_close(void)
{
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1, "shutdown-%ld", (long)getpid());
    int listener = socket(AF_UNIX, SOCK_STREAM, 0);
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK_RET(bind(listener, (struct sockaddr *)&addr, sizeof(addr)), 0, "bind abstract listener");
    CHECK_RET(listen(listener, 1), 0, "listen without accepting");
    CHECK_RET(connect(client, (struct sockaddr *)&addr, sizeof(addr)), 0, "queue client");
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = 0 };
    CHECK_RET(epoll_ctl(ep, EPOLL_CTL_ADD, client, &ev), 0, "observe queued connection");
    CHECK_RET(epoll_wait(ep, &ev, 1, 0), 0, "no hangup before listener close");
    close(listener);
    CHECK_RET(epoll_wait(ep, &ev, 1, 1000), 1, "listener close wakes epoll");
    CHECK_RET(ev.events, EPOLLHUP | EPOLLERR, "pending connection gets HUP and ERR");
    close(ep);
    CHECK_RET(readiness(client), POLLIN | POLLOUT | POLLRDHUP | POLLHUP | POLLERR,
              "discarded connection reports reset and hangup");
    char c;
    CHECK_ERR(recv(client, &c, 1, MSG_DONTWAIT), ECONNRESET, "unaccepted connection reset");
    CHECK_RET(recv(client, &c, 1, MSG_DONTWAIT), 0, "EOF after reset");
    check_full_hangup(client);
    close(client);
}

static void check_queued_rights(void)
{
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) < 0) {
        CHECK(0, "socketpair for queued rights");
        return;
    }
    int fd = open("/dev/null", O_RDONLY);
    CHECK(fd >= 0, "open descriptor for SCM_RIGHTS");
    char byte = 'q';
    struct iovec iov = { .iov_base = &byte, .iov_len = 1 };
    union {
        struct cmsghdr align;
        char bytes[CMSG_SPACE(sizeof(int))];
    } control = {0};
    struct msghdr msg = {
        .msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes)
    };
    struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
    cm->cmsg_level = SOL_SOCKET;
    cm->cmsg_type = SCM_RIGHTS;
    cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &fd, sizeof(fd));
    CHECK_RET(sendmsg(sv[0], &msg, MSG_NOSIGNAL), 1, "queue descriptor and byte");
    close(fd);
    CHECK_RET(shutdown(sv[1], SHUT_RDWR), 0, "explicit shutdown with pending rights");
    memset(&control, 0, sizeof(control));
    byte = 0;
    CHECK(recvmsg(sv[1], &msg, 0) == 1 && byte == 'q', "queued byte survives SHUT_RDWR");
    cm = CMSG_FIRSTHDR(&msg);
    int received = -1;
    if (cm && cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
        cm->cmsg_len == CMSG_LEN(sizeof(int)))
        memcpy(&received, CMSG_DATA(cm), sizeof(received));
    CHECK(received >= 0 && fcntl(received, F_GETFD) >= 0, "received descriptor remains valid");
    if (received >= 0)
        close(received);
    CHECK_RET(recv(sv[1], &byte, 1, 0), 0, "EOF after rights");
    close(sv[0]);
    close(sv[1]);
}

static void check_unread_close(void)
{
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) < 0) {
        CHECK(0, "socketpair for unread close");
        return;
    }
    CHECK_RET(send(sv[0], "a", 1, MSG_NOSIGNAL), 1, "leave unread data at closing peer");
    CHECK_RET(send(sv[1], "b", 1, MSG_NOSIGNAL), 1, "queue response before close");
    close(sv[1]);
    char byte;
    CHECK_ERR(send(sv[0], "x", 1, MSG_NOSIGNAL), EPIPE, "send fails without consuming reset");
    CHECK(recv(sv[0], &byte, 1, 0) == 1 && byte == 'b', "response precedes reset");
    CHECK_ERR(recv(sv[0], &byte, 1, 0), ECONNRESET, "report reset once after draining");
    CHECK_RET(recv(sv[0], &byte, 1, 0), 0, "EOF follows reset");
    close(sv[0]);
}

int main(void)
{
    TEST_START("shutdown");

    /* ================================================================
     * 1. shutdown connected socket with SHUT_WR
     *
     * Verify that SHUT_WR makes the peer pollable and returns EOF from
     * recv. Nix sandbox builders rely on this control-socket transition;
     * missing peer EOF leaves the builder and its supervisor blocked.
     * ================================================================ */
    {
        int sv[2];
        CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
                  "create socketpair");
        CHECK_RET(shutdown(sv[0], SHUT_WR), 0,
                  "shutdown SHUT_WR returns 0");

        struct pollfd peer = {
            .fd = sv[1],
            .events = POLLIN | POLLRDHUP,
        };
        CHECK_RET(poll(&peer, 1, 1000), 1,
                  "peer observes SHUT_WR readiness");
        CHECK((peer.revents & (POLLIN | POLLRDHUP)) != 0,
              "peer reports readable EOF or read hangup");

        CHECK_RET(fcntl(sv[1], F_SETFL, O_NONBLOCK), 0,
                  "set peer nonblocking before EOF recv");
        char byte;
        CHECK_RET((int)recv(sv[1], &byte, sizeof(byte), 0), 0,
                  "peer recv returns EOF after SHUT_WR");
        CHECK(!(peer.revents & POLLHUP), "SHUT_WR alone is not a full hangup");

        int ep = epoll_create1(0);
        CHECK(ep >= 0, "create epoll instance");
        struct epoll_event event = { .events = 0 };
        CHECK_RET(epoll_ctl(ep, EPOLL_CTL_ADD, sv[1], &event), 0,
                  "watch for implicit hangup only");
        CHECK_RET(epoll_wait(ep, &event, 1, 0), 0, "no EPOLLHUP before close");
        close(sv[0]);
        check_full_hangup(sv[1]);
        CHECK_RET(epoll_wait(ep, &event, 1, 0), 1, "peer close wakes epoll");
        CHECK_RET(event.events, EPOLLHUP, "epoll returns only implicit hangup");
        close(ep);
        close(sv[1]);
    }

    /* ================================================================
     * 2. shutdown connected socket with SHUT_RD
     * ================================================================ */
    {
        int sv[2];
        CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
                  "create socketpair");
        CHECK_RET(shutdown(sv[0], SHUT_RD), 0,
                  "shutdown SHUT_RD returns 0");
        close(sv[0]);
        close(sv[1]);
    }

    /* ================================================================
     * 3. shutdown connected socket with SHUT_RDWR
     * ================================================================ */
    {
        int sv[2];
        CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
                  "create socketpair");
        CHECK_RET(shutdown(sv[0], SHUT_RDWR), 0,
                  "shutdown SHUT_RDWR returns 0");
        CHECK_RET(shutdown(sv[0], SHUT_RDWR), 0, "repeat full shutdown");
        char c;
        CHECK_ERR(send(sv[0], "x", 1, MSG_NOSIGNAL), EPIPE, "send after full shutdown");
        CHECK_RET(recv(sv[0], &c, 1, MSG_DONTWAIT), 0, "recv after full shutdown");
        check_full_hangup(sv[0]);
        check_full_hangup(sv[1]);
        close(sv[0]);
        close(sv[1]);
    }

    /* ================================================================
     * 4. 无效 how (99) — EINVAL
     * ================================================================ */
    {
        int sv[2];
        CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
                  "create socketpair");
        CHECK_ERR(shutdown(sv[0], 99),
                  EINVAL, "shutdown with invalid how returns EINVAL");
        close(sv[0]);
        close(sv[1]);
    }

    /* ================================================================
     * 5. 无效 fd (-1) — EBADF
     * ================================================================ */
    {
        CHECK_ERR(shutdown(-1, SHUT_RDWR),
                  EBADF, "shutdown(fd=-1) returns EBADF");
    }

    /* ================================================================
     * 6. 已关闭 fd — EBADF
     * ================================================================ */
    {
        int sv[2];
        CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0,
                  "create socketpair");
        close(sv[0]);

        CHECK_ERR(shutdown(sv[0], SHUT_RDWR),
                  EBADF, "shutdown on closed fd returns EBADF");

        close(sv[1]);
    }

    /* ================================================================
     * 7. 非 socket fd — ENOTSOCK
     * ================================================================ */
    {
        int fd = open("/dev/null", O_RDONLY);
        CHECK(fd >= 0, "open /dev/null for non-socket test");

        CHECK_ERR(shutdown(fd, SHUT_RDWR),
                  ENOTSOCK, "shutdown on non-socket fd returns ENOTSOCK");

        close(fd);
    }

    check_half_close(SHUT_WR);
    check_half_close(SHUT_RD);
    check_backpressure();
    check_waiting_epoll();
    check_listener_close();
    check_queued_rights();
    check_unread_close();
    TEST_DONE();
}
