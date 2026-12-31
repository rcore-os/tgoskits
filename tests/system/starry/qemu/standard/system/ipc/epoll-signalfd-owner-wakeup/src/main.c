#define _GNU_SOURCE
#include "test_framework.h"

#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * Linux registers against the adding task's sighand, but signalfd_poll
 * examines the current task's private and shared pending signals. Rechecking
 * epfd may discard a candidate, not consume a signal or move the registration
 * to a forked child's sighand. Keep each poller alive through the recheck.
 */

struct poll_once_arg {
    int epfd;
    int done_wr;
    int release_rd;
};

struct signal_arg {
    pid_t tgid;
    pid_t tid;
    int result;
    int done_wr;
};

static void *poll_once(void *opaque)
{
    struct poll_once_arg *arg = opaque;
    struct pollfd pfd = { .fd = arg->epfd, .events = POLLIN, .revents = 0 };
    char done = poll(&pfd, 1, 0) == 0 ? 'd' : 'x';
    ssize_t ignored = write(arg->done_wr, &done, 1);
    (void)ignored;
    char release = 0;
    ignored = read(arg->release_rd, &release, 1);
    (void)ignored;
    return NULL;
}

static void *signal_now(void *opaque)
{
    struct signal_arg *arg = opaque;
    arg->result = (int)syscall(SYS_tgkill, arg->tgid, arg->tid, SIGUSR1);
    char done = 's';
    ssize_t ignored = write(arg->done_wr, &done, 1);
    (void)ignored;
    return NULL;
}

static int start_signal_thread(pthread_t *thread, struct signal_arg *arg, int done_pipe[2],
                               pid_t tgid, pid_t tid)
{
    if (pipe(done_pipe) != 0) {
        done_pipe[0] = -1;
        done_pipe[1] = -1;
        return -1;
    }
    arg->tgid = tgid;
    arg->tid = tid;
    arg->result = -1;
    arg->done_wr = done_pipe[1];
    int rc = pthread_create(thread, NULL, signal_now, arg);
    if (rc != 0) {
        close(done_pipe[0]);
        close(done_pipe[1]);
        done_pipe[0] = -1;
        done_pipe[1] = -1;
        return -1;
    }
    return 0;
}

static int finish_signal_thread(pthread_t thread, struct signal_arg *arg, int done_pipe[2])
{
    if (done_pipe[0] < 0) {
        return -1;
    }
    int joined = pthread_join(thread, NULL);
    char done = 0;
    ssize_t got = read(done_pipe[0], &done, 1);
    close(done_pipe[0]);
    close(done_pipe[1]);
    return (joined == 0 && got == 1 && arg->result == 0) ? 0 : -1;
}

static int drain_signalfd(int sfd)
{
    struct signalfd_siginfo info;
    ssize_t n = read(sfd, &info, sizeof(info));
    return n == (ssize_t)sizeof(info) && info.ssi_signo == SIGUSR1 ? 0 : -1;
}

static void check_signalfd_copy_fault(int sfd, sigset_t mask);

int main(void)
{
    TEST_START("epoll rechecks signalfd in the caller's view without moving the wake source");

    sigset_t mask;
    CHECK(sigemptyset(&mask) == 0, "sigemptyset");
    CHECK(sigaddset(&mask, SIGUSR1) == 0, "sigaddset SIGUSR1");
    CHECK_RET(pthread_sigmask(SIG_BLOCK, &mask, NULL), 0, "block SIGUSR1 in the main thread");

    int sfd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    CHECK(sfd >= 0, "signalfd");
    int epfd = epoll_create1(0);
    CHECK(epfd >= 0, "epoll_create1");

    struct epoll_event ev = { .events = EPOLLIN, .data.u64 = 0x51 };
    CHECK_RET(epoll_ctl(epfd, EPOLL_CTL_ADD, sfd, &ev), 0, "add the signalfd to epoll");

    pid_t tgid = getpid();
    pid_t tid = (pid_t)syscall(SYS_gettid);

    /* Establish a real candidate before the other thread checks epfd. */
    CHECK_RET(syscall(SYS_tgkill, tgid, tid, SIGUSR1), 0, "signal the main thread");
    struct pollfd readable = { .fd = sfd, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&readable, 1, 1000), 1, "the signalfd becomes readable");
    struct pollfd queued = { .fd = epfd, .events = POLLIN };
    CHECK_RET(poll(&queued, 1, 0), 1, "the owner observes the queued epoll candidate");
    CHECK(queued.revents == POLLIN, "the candidate makes epfd readable");

    /* Linux __ep_eventpoll_poll removes a candidate if it is not ready for
     * the caller, even when another thread can still read the signal. */
    int pending_done[2];
    int pending_release[2];
    CHECK_RET(pipe(pending_done), 0, "pipe for the pending-state poller status");
    CHECK_RET(pipe(pending_release), 0, "pipe for the pending-state poller release");
    struct poll_once_arg pending_arg = {
        .epfd = epfd,
        .done_wr = pending_done[1],
        .release_rd = pending_release[0],
    };
    pthread_t pending_worker;
    CHECK_RET(pthread_create(&pending_worker, NULL, poll_once, &pending_arg), 0,
              "spawn the pending-state poller thread");
    char pending_status = 0;
    CHECK_RET(read(pending_done[0], &pending_status, 1), 1,
              "the pending-state poller finished poll(epfd)");
    CHECK(pending_status == 'd',
          "poll(epfd) from another thread does not see the owner's private signal");
    struct epoll_event pending_out[4];
    int pending_n = epoll_wait(epfd, pending_out, 4, 0);
    char pending_release_byte = 'r';
    ssize_t pending_ignored = write(pending_release[1], &pending_release_byte, 1);
    (void)pending_ignored;
    CHECK_RET(pthread_join(pending_worker, NULL), 0, "join the pending-state poller thread");
    CHECK_RET(pending_n, 0, "the foreign recheck removed the stale epoll candidate");
    CHECK_RET(drain_signalfd(sfd), 0, "the owner's private SIGUSR1 remains readable");
    close(pending_done[0]);
    close(pending_done[1]);
    close(pending_release[0]);
    close(pending_release[1]);

    /* Create a distinct stale entry, this time by draining before the poll. */
    CHECK_RET(syscall(SYS_tgkill, tgid, tid, SIGUSR1), 0, "queue a fresh private signal");
    CHECK_RET(poll(&queued, 1, 0), 1, "a new signal queues the same interest again");
    CHECK_RET(drain_signalfd(sfd), 0, "make the new candidate stale before the recheck");
    int done_pipe[2];
    int release_pipe[2];
    CHECK_RET(pipe(done_pipe), 0, "pipe for the poller thread status");
    CHECK_RET(pipe(release_pipe), 0, "pipe for the poller thread release");
    struct poll_once_arg arg = {
        .epfd = epfd,
        .done_wr = done_pipe[1],
        .release_rd = release_pipe[0],
    };
    pthread_t worker;
    CHECK_RET(pthread_create(&worker, NULL, poll_once, &arg), 0, "spawn the poller thread");
    char done = 0;
    CHECK_RET(read(done_pipe[0], &done, 1), 1, "the poller thread finished poll(epfd)");
    CHECK(done == 'd', "poll(epfd) from another thread reports no stale readiness");

    struct epoll_event out[4];
    struct signal_arg sigarg;
    pthread_t signaler;
    int signal_done[2];
    CHECK_RET(start_signal_thread(&signaler, &sigarg, signal_done, tgid, tid), 0,
              "spawn the signaler thread");
    int n = epoll_wait(epfd, out, 4, 2000);
    CHECK_RET(finish_signal_thread(signaler, &sigarg, signal_done), 0,
              "the signaler thread sent its signal");
    char release = 'r';
    ssize_t ignored = write(release_pipe[1], &release, 1);
    (void)ignored;
    CHECK_RET(pthread_join(worker, NULL), 0, "join the poller thread");
    CHECK_RET(n, 1, "epoll_wait still receives the thread-directed signal");
    CHECK(n == 1 && out[0].events == EPOLLIN && out[0].data.u64 == ev.data.u64,
          "a new signal delivers EPOLLIN with the original registration data");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the thread-directed signal");
    close(done_pipe[0]);
    close(done_pipe[1]);
    close(release_pipe[0]);
    close(release_pipe[1]);

    /* The level-triggered interest is queued again and stale after the drain
     * above, so a forked child polling epfd exercises the inherited case. */
    int child_done[2];
    int child_release[2];
    CHECK_RET(pipe(child_done), 0, "pipe for the child poller status");
    CHECK_RET(pipe(child_release), 0, "pipe for the child poller release");
    pid_t child = fork();
    CHECK(child >= 0, "fork");
    if (child == 0) {
        struct pollfd pfd = { .fd = epfd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, 0);
        char status = (pr == 0) ? 'o' : 'x';
        ssize_t child_ignored = write(child_done[1], &status, 1);
        (void)child_ignored;
        char child_release_byte = 0;
        child_ignored = read(child_release[0], &child_release_byte, 1);
        (void)child_ignored;
        _exit(pr == 0 ? 0 : 1);
    }
    char child_status = 0;
    CHECK_RET(read(child_done[0], &child_status, 1), 1, "the child finished poll(epfd)");
    CHECK(child_status == 'o', "poll(epfd) from a forked child reports no stale readiness");

    CHECK_RET(kill(tgid, SIGUSR1), 0, "send a process-directed signal after the child poll");
    n = epoll_wait(epfd, out, 4, 2000);
    char child_release_byte = 'r';
    ignored = write(child_release[1], &child_release_byte, 1);
    (void)ignored;
    int status = 0;
    CHECK_RET(waitpid(child, &status, 0), child, "reap the child poller");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "the child poller succeeded");
    CHECK_RET(n, 1, "epoll_wait still receives the process-directed signal");
    CHECK(n == 1 && (out[0].events & EPOLLIN) != 0, "the delivered event after fork is EPOLLIN");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the final signal");

    /* One persistent edge-triggered interest observes successive signals. */
    int et_epfd = epoll_create1(0);
    CHECK(et_epfd >= 0, "epoll_create1 for the edge signalfd");
    struct epoll_event et_ev = { .events = EPOLLIN | EPOLLET, .data.u64 = 0x63 };
    CHECK_RET(epoll_ctl(et_epfd, EPOLL_CTL_ADD, sfd, &et_ev), 0,
              "add the signalfd as edge-triggered");
    pthread_t et_signaler;
    int et_done[2];
    CHECK_RET(start_signal_thread(&et_signaler, &sigarg, et_done, tgid, tid), 0,
              "spawn the edge signaler");
    int et_n = epoll_wait(et_epfd, out, 4, 2000);
    CHECK_RET(finish_signal_thread(et_signaler, &sigarg, et_done), 0,
              "the edge signaler sent its signal");
    CHECK_RET(et_n, 1, "edge-triggered owner epoll_wait receives the signal");
    CHECK(et_n == 1 && (out[0].events & EPOLLIN) != 0, "the edge delivered event is EPOLLIN");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the edge signal");
    pthread_t et_signaler2;
    int et_done2[2];
    CHECK_RET(start_signal_thread(&et_signaler2, &sigarg, et_done2, tgid, tid), 0,
              "spawn the second edge signaler");
    int et_n2 = epoll_wait(et_epfd, out, 4, 2000);
    CHECK_RET(finish_signal_thread(et_signaler2, &sigarg, et_done2), 0,
              "the second edge signaler sent its signal");
    CHECK_RET(et_n2, 1, "edge-triggered epoll_wait receives the next signal");
    CHECK(et_n2 == 1 && (out[0].events & EPOLLIN) != 0, "the second edge event is EPOLLIN");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the second edge signal");
    close(et_epfd);

    /* The owner waiting through an outer nested epoll also receives the next
     * thread-directed signal. */
    int inner = epoll_create1(0);
    int outer = epoll_create1(0);
    CHECK(inner >= 0, "nested inner epoll");
    CHECK(outer >= 0, "nested outer epoll");
    struct epoll_event inner_ev = { .events = EPOLLIN, .data.u64 = 0x61 };
    struct epoll_event outer_ev = { .events = EPOLLIN, .data.u64 = 0x62 };
    CHECK_RET(epoll_ctl(inner, EPOLL_CTL_ADD, sfd, &inner_ev), 0,
              "add the signalfd to the nested inner epoll");
    CHECK_RET(epoll_ctl(outer, EPOLL_CTL_ADD, inner, &outer_ev), 0,
              "add the nested inner epoll to the outer epoll");
    pthread_t nested_signaler;
    int nested_done[2];
    CHECK_RET(start_signal_thread(&nested_signaler, &sigarg, nested_done, tgid, tid), 0,
              "spawn the nested signaler");
    int nested_n = epoll_wait(outer, out, 4, 2000);
    CHECK_RET(finish_signal_thread(nested_signaler, &sigarg, nested_done), 0,
              "the nested signaler sent its signal");
    CHECK_RET(nested_n, 1, "nested owner epoll_wait receives the thread-directed signal");
    CHECK(nested_n == 1 && (out[0].events & EPOLLIN) != 0, "the nested delivered event is EPOLLIN");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the nested signal");
    close(outer);
    close(inner);

    /* Edge-triggered signalfd nested inside a level-triggered outer epoll:
     * waiting only on the outer epoll still observes two independent signals
     * without consuming the inner edge, and the inner event remains
     * deliverable afterwards. */
    int nested_et_inner = epoll_create1(0);
    int nested_et_outer = epoll_create1(0);
    CHECK(nested_et_inner >= 0, "nested edge inner epoll");
    CHECK(nested_et_outer >= 0, "nested edge outer epoll");
    struct epoll_event nested_et_inner_ev = { .events = EPOLLIN | EPOLLET, .data.u64 = 0x64 };
    struct epoll_event nested_et_outer_ev = { .events = EPOLLIN, .data.u64 = 0x65 };
    CHECK_RET(epoll_ctl(nested_et_inner, EPOLL_CTL_ADD, sfd, &nested_et_inner_ev), 0,
              "add the signalfd to the nested edge inner epoll");
    CHECK_RET(epoll_ctl(nested_et_outer, EPOLL_CTL_ADD, nested_et_inner, &nested_et_outer_ev), 0,
              "add the nested edge inner epoll to its outer epoll");
    for (int round = 0; round < 2; round++) {
        pthread_t round_signaler;
        struct signal_arg round_arg;
        int round_pipe[2];
        CHECK_RET(start_signal_thread(&round_signaler, &round_arg, round_pipe, tgid, tid), 0,
                  "spawn the nested edge signaler");
        struct epoll_event et_out[4];
        memset(et_out, 0, sizeof et_out);
        int outer_n = epoll_wait(nested_et_outer, et_out, 4, 2000);
        CHECK_RET(finish_signal_thread(round_signaler, &round_arg, round_pipe), 0,
                  "the nested edge signaler sent its signal");
        CHECK_RET(outer_n, 1, "outer epoll_wait returns exactly one event");
        CHECK(outer_n == 1 && (et_out[0].events & EPOLLIN) != 0,
              "outer event reports EPOLLIN");
        CHECK(outer_n == 1 && et_out[0].data.u64 == 0x65, "outer event carries the outer data");

        struct epoll_event inner_out[4];
        memset(inner_out, 0, sizeof inner_out);
        int inner_n = epoll_wait(nested_et_inner, inner_out, 4, 0);
        CHECK_RET(inner_n, 1, "inner edge event remains deliverable after the outer query");
        CHECK(inner_n == 1 && (inner_out[0].events & EPOLLIN) != 0,
              "inner event reports EPOLLIN");
        CHECK(inner_n == 1 && inner_out[0].data.u64 == 0x64, "inner event carries the inner data");

        struct signalfd_siginfo info;
        ssize_t got = read(sfd, &info, sizeof(info));
        CHECK_RET(got, (ssize_t)sizeof(info), "read the nested edge signal");
        CHECK(got == (ssize_t)sizeof(info) && info.ssi_signo == SIGUSR1,
              "nested edge signal number is SIGUSR1");

        memset(et_out, 0, sizeof et_out);
        int cleared = epoll_wait(nested_et_outer, et_out, 4, 0);
        CHECK_RET(cleared, 0, "outer epoll reports no readiness after the drain");
    }
    close(nested_et_outer);
    close(nested_et_inner);

    close(epfd);
    check_signalfd_copy_fault(sfd, mask);
    close(sfd);
    TEST_DONE();
}

static void check_signalfd_copy_fault(int sfd, sigset_t mask)
{
    size_t page = getpagesize();
    char *pages = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(pages != MAP_FAILED, "map two pages for signalfd records");
    if (pages == MAP_FAILED)
        return;

    char *guard = pages + page;
    CHECK_RET(mprotect(guard, page, PROT_NONE), 0, "protect the second record");
    CHECK_RET(sigaddset(&mask, SIGUSR2), 0, "include a second distinct signal");
    CHECK_RET(pthread_sigmask(SIG_BLOCK, &mask, NULL), 0, "block both signals");
    CHECK_RET(signalfd(sfd, &mask, SFD_NONBLOCK), sfd, "read both signals via signalfd");
    CHECK_RET(raise(SIGUSR1), 0, "queue the first record");
    CHECK_RET(raise(SIGUSR2), 0, "queue the second record");

    struct signalfd_siginfo *first = (void *)(guard - sizeof(*first));
    CHECK_RET(read(sfd, first, 2 * sizeof(*first)), sizeof(*first),
              "a second copy fault returns one complete record");
    CHECK(first->ssi_signo == SIGUSR1, "the first record contains SIGUSR1");
    sigset_t pending;
    CHECK(sigpending(&pending) == 0 && sigismember(&pending, SIGUSR2) == 0,
          "SIGUSR2 is not merely hidden by the signalfd mask");
    CHECK_ERR(read(sfd, first, sizeof(*first)), EAGAIN, "the faulting second signal was dequeued");

    CHECK_RET(raise(SIGUSR1), 0, "queue a record for the first-copy fault");
    CHECK_ERR(read(sfd, guard, sizeof(*first)), EFAULT, "a first copy fault returns EFAULT");
    CHECK_ERR(read(sfd, first, sizeof(*first)), EAGAIN, "the faulting first signal was dequeued");
    CHECK_CLEANUP(munmap(pages, 2 * page) == 0, "unmap the signalfd record pages");
}
