#define _GNU_SOURCE
#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * A nested epoll descriptor must stop reporting readiness once the only
 * watched file has been drained by a direct read() (issue #3422). Dropping
 * the stale readiness must not lose a later wakeup: after the stale entry is
 * cleared, a new write must wake both a nested epoll_wait() and poll(epfd).
 */
static pid_t write_later(int fd, const char *byte)
{
    pid_t pid = fork();
    if (pid == 0) {
        usleep(300 * 1000);
        ssize_t ignored = write(fd, byte, 1);
        (void)ignored;
        _exit(0);
    }
    return pid;
}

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

    /* A later write must still wake a nested epoll_wait despite the stale recheck. */
    pid_t pid = write_later(p[1], "y");
    CHECK(pid >= 0, "fork writer for nested epoll_wait");
    int woke = epoll_wait(ep1, out, 4, 5000);
    CHECK_RET(woke, 1, "epoll_wait(ep1) is woken by a later write");
    if (woke == 1) {
        CHECK((out[0].events & EPOLLIN) != 0, "nested epoll_wait reports EPOLLIN");
    }
    waitpid(pid, NULL, 0);
    CHECK_RET(read(p[0], &c, 1), 1, "drain after nested wakeup");
    CHECK_RET(poll(&pfd, 1, 0), 0, "poll(ep2) clears the stale entry again");

    /* The same must hold for poll(epfd) blocking on the stale-rechecked epoll. */
    pid = write_later(p[1], "z");
    CHECK(pid >= 0, "fork writer for poll(ep2)");
    struct pollfd blocking = { .fd = ep2, .events = POLLIN, .revents = 0 };
    int woke_poll = poll(&blocking, 1, 5000);
    CHECK_RET(woke_poll, 1, "poll(ep2) is woken by a later write");
    if (woke_poll == 1) {
        CHECK((blocking.revents & POLLIN) != 0, "blocking poll(ep2) reports POLLIN");
    }
    waitpid(pid, NULL, 0);

    close(ep1);
    close(ep2);
    close(p[0]);
    close(p[1]);
    TEST_DONE();
}
