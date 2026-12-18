#define _GNU_SOURCE
#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <sys/epoll.h>
#include <unistd.h>

/*
 * A nested epoll descriptor must stop reporting readiness once the only
 * watched file has been drained by a direct read(). The inner epoll is
 * polled/waited through instead of being epoll_wait'ed itself, which is the
 * path that used to trust its stale ready queue (issue #3422).
 */
int main(void)
{
    TEST_START("epoll nested stale readiness after direct drain");

    int p[2];
    CHECK_RET(pipe2(p, O_NONBLOCK), 0, "pipe2");
    int ep2 = epoll_create1(0);
    int ep1 = epoll_create1(0);
    CHECK(ep2 >= 0, "epoll_create1 inner");
    CHECK(ep1 >= 0, "epoll_create1 outer");

    struct epoll_event ev_pipe = { .events = EPOLLIN, .data.u64 = 1 };
    struct epoll_event ev_epoll = { .events = EPOLLIN, .data.u64 = 2 };
    CHECK_RET(epoll_ctl(ep2, EPOLL_CTL_ADD, p[0], &ev_pipe), 0, "add pipe read end to ep2");
    CHECK_RET(epoll_ctl(ep1, EPOLL_CTL_ADD, ep2, &ev_epoll), 0, "add ep2 to ep1");

    CHECK_RET(write(p[1], "n", 1), 1, "write one byte");

    struct pollfd ready = { .fd = ep2, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&ready, 1, 0), 1, "ep2 reports POLLIN while data is pending");
    CHECK((ready.revents & POLLIN) != 0, "pending data yields POLLIN");

    char c = 0;
    CHECK_RET(read(p[0], &c, 1), 1, "drain the pipe directly without epoll_wait");

    struct pollfd pfd = { .fd = ep2, .events = POLLIN, .revents = 0 };
    int pr = poll(&pfd, 1, 0);
    struct epoll_event out[4];
    int er = epoll_wait(ep1, out, 4, 0);

    CHECK_RET(pr, 0, "poll(ep2) reports no stale readiness after drain");
    CHECK((pfd.revents & POLLIN) == 0, "poll(ep2) revents has no stale POLLIN");
    CHECK_RET(er, 0, "epoll_wait(ep1) reports no stale readiness after drain");

    close(ep1);
    close(ep2);
    close(p[0]);
    close(p[1]);
    TEST_DONE();
}
