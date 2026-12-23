#define _GNU_SOURCE
#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * A nested epoll descriptor must stop reporting readiness once the only
 * watched file has been drained by a direct read() (issue #3422). Each first
 * query entry (inner poll, inner select, outer epoll_wait) is verified on its
 * own fresh pipe and epoll pair so a cleanup performed by another entry can
 * never make a later assertion pass trivially. Dropping the stale readiness
 * must not lose a later wakeup.
 */
enum first_query_kind {
    FIRST_QUERY_POLL,
    FIRST_QUERY_SELECT,
    FIRST_QUERY_EPOLL_WAIT,
};

static const char *first_query_name(enum first_query_kind kind)
{
    switch (kind) {
    case FIRST_QUERY_POLL:
        return "poll(inner)";
    case FIRST_QUERY_SELECT:
        return "select(inner)";
    case FIRST_QUERY_EPOLL_WAIT:
        return "epoll_wait(outer)";
    }
    return "unknown";
}

static pid_t write_from_child(int fd, const char *byte)
{
    pid_t pid = fork();
    if (pid == 0) {
        ssize_t ignored = write(fd, byte, 1);
        (void)ignored;
        _exit(0);
    }
    return pid;
}

static void run_independent_stale_case(enum first_query_kind kind)
{
    const char *name = first_query_name(kind);
    char msg[192];
    int p[2] = { -1, -1 };
    int inner = -1;
    int outer = -1;

    snprintf(msg, sizeof msg, "%s: fresh pipe for the independent entry case", name);
    CHECK_RET(pipe2(p, O_NONBLOCK), 0, msg);
    if (p[0] < 0 || p[1] < 0) {
        return;
    }
    inner = epoll_create1(0);
    outer = epoll_create1(0);
    snprintf(msg, sizeof msg, "%s: create inner epoll", name);
    CHECK(inner >= 0, msg);
    snprintf(msg, sizeof msg, "%s: create outer epoll", name);
    CHECK(outer >= 0, msg);
    if (inner < 0 || outer < 0) {
        close(outer);
        close(inner);
        close(p[0]);
        close(p[1]);
        return;
    }

    struct epoll_event ev_pipe = { .events = EPOLLIN, .data.u64 = 0x11 };
    struct epoll_event ev_inner = { .events = EPOLLIN, .data.u64 = 0x22 };
    snprintf(msg, sizeof msg, "%s: add the pipe read end to the inner epoll", name);
    CHECK_RET(epoll_ctl(inner, EPOLL_CTL_ADD, p[0], &ev_pipe), 0, msg);
    snprintf(msg, sizeof msg, "%s: add the inner epoll to the outer epoll", name);
    CHECK_RET(epoll_ctl(outer, EPOLL_CTL_ADD, inner, &ev_inner), 0, msg);

    snprintf(msg, sizeof msg, "%s: write one byte to build both candidates", name);
    CHECK_RET(write(p[1], "n", 1), 1, msg);

    /* Bounded poll of the outer epoll confirms both queued candidates exist
     * before the pipe is drained. */
    struct pollfd ready_outer = { .fd = outer, .events = POLLIN, .revents = 0 };
    snprintf(msg, sizeof msg, "%s: bounded poll confirms outer readiness before drain", name);
    CHECK_RET(poll(&ready_outer, 1, 1000), 1, msg);

    char c = 0;
    snprintf(msg, sizeof msg, "%s: drain the pipe directly before the first query", name);
    CHECK_RET(read(p[0], &c, 1), 1, msg);

    /* First and only query entry for this freshly drained state. */
    if (kind == FIRST_QUERY_POLL) {
        struct pollfd pfd = { .fd = inner, .events = POLLIN, .revents = 0 };
        snprintf(msg, sizeof msg, "%s: first query returns 0 without stale readiness", name);
        CHECK_RET(poll(&pfd, 1, 0), 0, msg);
        snprintf(msg, sizeof msg, "%s: first query leaves revents cleared", name);
        CHECK(pfd.revents == 0, msg);
    } else if (kind == FIRST_QUERY_SELECT) {
        fd_set readfds;
        FD_ZERO(&readfds);
        FD_SET(inner, &readfds);
        struct timeval zero_tv = { 0, 0 };
        snprintf(msg, sizeof msg, "%s: first query returns 0 after drain", name);
        CHECK_RET(select(inner + 1, &readfds, NULL, NULL, &zero_tv), 0, msg);
        snprintf(msg, sizeof msg, "%s: first query clears the descriptor from the set", name);
        CHECK(FD_ISSET(inner, &readfds) == 0, msg);
    } else {
        struct epoll_event out[4];
        memset(out, 0, sizeof out);
        snprintf(msg, sizeof msg, "%s: first query returns 0 after drain", name);
        CHECK_RET(epoll_wait(outer, out, 4, 0), 0, msg);
    }

    /* A later write wakes through the very same entry. */
    snprintf(msg, sizeof msg, "%s: write again after the first query", name);
    CHECK_RET(write(p[1], "y", 1), 1, msg);
    if (kind == FIRST_QUERY_POLL) {
        struct pollfd pfd = { .fd = inner, .events = POLLIN, .revents = 0 };
        snprintf(msg, sizeof msg, "%s: bounded wait wakes through the same entry", name);
        int pr = poll(&pfd, 1, 2000);
        CHECK_RET(pr, 1, msg);
        snprintf(msg, sizeof msg, "%s: woken poll reports POLLIN", name);
        CHECK((pfd.revents & POLLIN) != 0, msg);
    } else if (kind == FIRST_QUERY_SELECT) {
        fd_set readfds;
        FD_ZERO(&readfds);
        FD_SET(inner, &readfds);
        struct timeval tv = { 2, 0 };
        snprintf(msg, sizeof msg, "%s: bounded wait wakes through the same entry", name);
        int sr = select(inner + 1, &readfds, NULL, NULL, &tv);
        CHECK_RET(sr, 1, msg);
        snprintf(msg, sizeof msg, "%s: woken select keeps the descriptor in the set", name);
        CHECK(FD_ISSET(inner, &readfds) != 0, msg);
    } else {
        struct epoll_event out[4];
        memset(out, 0, sizeof out);
        snprintf(msg, sizeof msg, "%s: bounded wait wakes through the same entry", name);
        int er = epoll_wait(outer, out, 4, 2000);
        CHECK_RET(er, 1, msg);
        snprintf(msg, sizeof msg, "%s: woken outer epoll_wait reports EPOLLIN", name);
        CHECK(er == 1 && (out[0].events & EPOLLIN) != 0, msg);
        snprintf(msg, sizeof msg, "%s: woken outer event carries the inner data", name);
        CHECK(er == 1 && out[0].data.u64 == 0x22, msg);
    }

    snprintf(msg, sizeof msg, "%s: drain the wakeup byte", name);
    CHECK_RET(read(p[0], &c, 1), 1, msg);
    if (kind == FIRST_QUERY_POLL) {
        struct pollfd pfd = { .fd = inner, .events = POLLIN, .revents = 0 };
        snprintf(msg, sizeof msg, "%s: cleared state polls 0 again", name);
        CHECK_RET(poll(&pfd, 1, 0), 0, msg);
    } else if (kind == FIRST_QUERY_SELECT) {
        fd_set readfds;
        FD_ZERO(&readfds);
        FD_SET(inner, &readfds);
        struct timeval zero_tv = { 0, 0 };
        snprintf(msg, sizeof msg, "%s: cleared state selects 0 again", name);
        CHECK_RET(select(inner + 1, &readfds, NULL, NULL, &zero_tv), 0, msg);
        snprintf(msg, sizeof msg, "%s: cleared state clears the descriptor again", name);
        CHECK(FD_ISSET(inner, &readfds) == 0, msg);
    } else {
        struct epoll_event out[4];
        memset(out, 0, sizeof out);
        snprintf(msg, sizeof msg, "%s: cleared state waits 0 again", name);
        CHECK_RET(epoll_wait(outer, out, 4, 0), 0, msg);
    }

    close(outer);
    close(inner);
    close(p[0]);
    close(p[1]);
}

int main(void)
{
    TEST_START("epoll nested stale readiness after direct drain");

    /* 1. Independent first-query entries: each round starts from its own fresh
     * drained pipe so one entry cannot clean up another entry's evidence. */
    run_independent_stale_case(FIRST_QUERY_POLL);
    run_independent_stale_case(FIRST_QUERY_SELECT);
    run_independent_stale_case(FIRST_QUERY_EPOLL_WAIT);

    /* 2. Later-write wake paths through a forked writer. The child writes
     * immediately: the assertions hold whether the byte lands before or after
     * the waiter enters the syscall, and the bounded timeouts prevent hangs. */
    int p[2];
    CHECK_RET(pipe2(p, O_NONBLOCK), 0, "pipe2 for the blocking wake cases");
    int ep2 = epoll_create1(0);
    int ep1 = epoll_create1(0);
    CHECK(ep2 >= 0, "epoll_create1 inner for blocking wake");
    CHECK(ep1 >= 0, "epoll_create1 outer for blocking wake");
    struct epoll_event ev_pipe = { .events = EPOLLIN, .data.u64 = 1 };
    struct epoll_event ev_epoll = { .events = EPOLLIN, .data.u64 = 2 };
    CHECK_RET(epoll_ctl(ep2, EPOLL_CTL_ADD, p[0], &ev_pipe), 0,
              "add pipe read end to ep2 for blocking wake");
    CHECK_RET(epoll_ctl(ep1, EPOLL_CTL_ADD, ep2, &ev_epoll), 0,
              "add ep2 to ep1 for blocking wake");

    struct epoll_event out[4];
    pid_t pid = write_from_child(p[1], "y");
    CHECK(pid >= 0, "fork writer for nested epoll_wait");
    int woke = epoll_wait(ep1, out, 4, 5000);
    CHECK_RET(woke, 1, "epoll_wait(ep1) is woken by a later write");
    if (woke == 1) {
        CHECK((out[0].events & EPOLLIN) != 0, "nested epoll_wait reports EPOLLIN");
        CHECK(out[0].data.u64 == 2, "nested epoll_wait reports the outer data");
    }
    waitpid(pid, NULL, 0);
    char c = 0;
    CHECK_RET(read(p[0], &c, 1), 1, "drain after nested wakeup");
    struct pollfd inner_pfd = { .fd = ep2, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&inner_pfd, 1, 0), 0, "poll(ep2) clears the stale entry again");

    pid = write_from_child(p[1], "z");
    CHECK(pid >= 0, "fork writer for poll(ep2)");
    struct pollfd blocking = { .fd = ep2, .events = POLLIN, .revents = 0 };
    int woke_poll = poll(&blocking, 1, 5000);
    CHECK_RET(woke_poll, 1, "poll(ep2) is woken by a later write");
    if (woke_poll == 1) {
        CHECK((blocking.revents & POLLIN) != 0, "blocking poll(ep2) reports POLLIN");
    }
    waitpid(pid, NULL, 0);
    CHECK_RET(read(p[0], &c, 1), 1, "drain the poll wakeup byte before the mode cases");

    /* 3. Edge-triggered inner epoll: the nested edge is delivered once per
     * write and the outer wait must not repeat it while the file stays
     * readable. */
    int ep_et = epoll_create1(0);
    int ep_outer_et = epoll_create1(0);
    CHECK(ep_et >= 0, "epoll_create1 edge inner");
    CHECK(ep_outer_et >= 0, "epoll_create1 edge outer");
    struct epoll_event ev_et_pipe = { .events = EPOLLIN | EPOLLET, .data.u64 = 3 };
    struct epoll_event ev_outer_et = { .events = EPOLLIN, .data.u64 = 4 };
    CHECK_RET(epoll_ctl(ep_et, EPOLL_CTL_ADD, p[0], &ev_et_pipe), 0,
              "add the pipe to the edge inner epoll");
    CHECK_RET(epoll_ctl(ep_outer_et, EPOLL_CTL_ADD, ep_et, &ev_outer_et), 0,
              "add the edge inner epoll to its outer epoll");
    CHECK_RET(write(p[1], "e", 1), 1, "write for the edge inner epoll");
    CHECK_RET(epoll_wait(ep_outer_et, out, 4, 2000), 1,
              "edge nested epoll_wait reports the first readiness");
    CHECK_RET(read(p[0], &c, 1), 1, "drain the edge pipe");
    struct pollfd et_pfd = { .fd = ep_et, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&et_pfd, 1, 0), 0, "edge inner epoll reports no stale readiness after drain");
    CHECK_RET(epoll_wait(ep_outer_et, out, 4, 0), 0,
              "edge outer epoll_wait does not repeat the consumed edge");
    pid_t et_pid = write_from_child(p[1], "f");
    CHECK(et_pid >= 0, "fork writer for the edge outer epoll");
    CHECK_RET(epoll_wait(ep_outer_et, out, 4, 5000), 1,
              "edge outer epoll_wait is woken by the next write");
    waitpid(et_pid, NULL, 0);
    CHECK_RET(read(p[0], &c, 1), 1, "drain the second edge pipe write");

    /* 4. One-shot inner epoll: the query does not consume the shot, the inner
     * wait does, and MOD re-arms it for the outer epoll. */
    int ep_os = epoll_create1(0);
    int ep_outer_os = epoll_create1(0);
    CHECK(ep_os >= 0, "epoll_create1 one-shot inner");
    CHECK(ep_outer_os >= 0, "epoll_create1 one-shot outer");
    struct epoll_event ev_os_pipe = { .events = EPOLLIN | EPOLLONESHOT, .data.u64 = 5 };
    struct epoll_event ev_outer_os = { .events = EPOLLIN, .data.u64 = 6 };
    CHECK_RET(epoll_ctl(ep_os, EPOLL_CTL_ADD, p[0], &ev_os_pipe), 0,
              "add the pipe to the one-shot inner epoll");
    CHECK_RET(epoll_ctl(ep_outer_os, EPOLL_CTL_ADD, ep_os, &ev_outer_os), 0,
              "add the one-shot inner epoll to its outer epoll");
    CHECK_RET(write(p[1], "o", 1), 1, "write for the one-shot inner epoll");
    CHECK_RET(epoll_wait(ep_outer_os, out, 4, 2000), 1,
              "one-shot nested epoll_wait reports the armed readiness");
    CHECK_RET(epoll_wait(ep_os, out, 4, 0), 1, "the one-shot inner epoll delivers its event");
    struct pollfd os_pfd = { .fd = ep_os, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&os_pfd, 1, 0), 0, "the fired one-shot inner epoll reports no readiness");
    CHECK_RET(epoll_ctl(ep_os, EPOLL_CTL_MOD, p[0], &ev_os_pipe), 0,
              "re-arm the one-shot inner interest");
    CHECK_RET(epoll_wait(ep_outer_os, out, 4, 0), 1,
              "the outer epoll sees the re-armed one-shot readiness");
    CHECK_RET(read(p[0], &c, 1), 1, "drain the one-shot pipe");
    close(ep_outer_os);
    close(ep_os);
    close(ep_outer_et);
    close(ep_et);

    /* 5. EOF readiness forwards EPOLLHUP even without an EPOLLHUP
     * subscription, and never synthesizes EPOLLIN alongside it. */
    int p_hup[2];
    CHECK_RET(pipe2(p_hup, O_NONBLOCK), 0, "pipe2 for the HUP case");
    int ep_hup = epoll_create1(0);
    CHECK(ep_hup >= 0, "epoll_create1 for the HUP case");
    struct epoll_event ev_hup = { .events = EPOLLIN, .data.u64 = 7 };
    CHECK_RET(epoll_ctl(ep_hup, EPOLL_CTL_ADD, p_hup[0], &ev_hup), 0,
              "add the HUP pipe to its epoll");
    close(p_hup[1]);
    struct epoll_event hup_out[4];
    int hup_n = epoll_wait(ep_hup, hup_out, 4, 0);
    CHECK_RET(hup_n, 1, "a closed write end yields one hang-up event");
    CHECK(hup_n == 1 && (hup_out[0].events & EPOLLHUP) != 0,
          "the event forwards EPOLLHUP without an EPOLLHUP subscription");
    CHECK(hup_n == 1 && (hup_out[0].events & EPOLLIN) == 0,
          "HUP does not synthesize EPOLLIN");
    struct pollfd hup_pfd = { .fd = ep_hup, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&hup_pfd, 1, 0), 1, "poll(ep_hup) reports the hang-up candidate");
    CHECK((hup_pfd.revents & POLLIN) != 0, "poll(ep_hup) reports the epoll as readable");
    close(ep_hup);
    close(p_hup[0]);

    close(ep1);
    close(ep2);
    close(p[0]);
    close(p[1]);
    TEST_DONE();
}

