#define _GNU_SOURCE
#include "test_framework.h"

#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * Rechecking an epoll descriptor from poll()/select() must not re-create the
 * registration of an interest it does not own. A signalfd interest binds its
 * waker to the thread that waits on it, so a poll(epfd) issued by another
 * thread or by a forked child that rebuilt the registration would move the
 * wakeup source away from the waiting thread and lose later signals.
 *
 * Both pollers stay alive until the waiting thread is done so their thread
 * sources keep the registration they may have stolen.
 */

struct poll_once_arg {
    int epfd;
    int result;
    int done_wr;
    int release_rd;
};

struct signal_arg {
    pid_t tgid;
    pid_t tid;
};

static void *poll_once(void *opaque)
{
    struct poll_once_arg *arg = opaque;
    struct pollfd pfd = { .fd = arg->epfd, .events = POLLIN, .revents = 0 };
    arg->result = poll(&pfd, 1, 0);
    char done = 'd';
    ssize_t ignored = write(arg->done_wr, &done, 1);
    (void)ignored;
    char release = 0;
    ignored = read(arg->release_rd, &release, 1);
    (void)ignored;
    return NULL;
}

static void *signal_later(void *opaque)
{
    struct signal_arg *arg = opaque;
    usleep(200 * 1000);
    (void)syscall(SYS_tgkill, arg->tgid, arg->tid, SIGUSR1);
    return NULL;
}

static int drain_signalfd(int sfd)
{
    struct signalfd_siginfo info;
    ssize_t n = read(sfd, &info, sizeof(info));
    return n == (ssize_t)sizeof(info) ? 0 : -1;
}

int main(void)
{
    TEST_START("epoll poll recheck keeps the signalfd wakeup owner");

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

    /* A thread-directed signal queues the interest; draining the signalfd
     * directly turns the queued entry into a stale one. */
    CHECK_RET(syscall(SYS_tgkill, tgid, tid, SIGUSR1), 0, "signal the main thread");
    struct pollfd readable = { .fd = sfd, .events = POLLIN, .revents = 0 };
    CHECK_RET(poll(&readable, 1, 1000), 1, "the signalfd becomes readable");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the signalfd directly without epoll_wait");

    /* Another thread in the same process polls epfd while the queued entry is
     * stale. It may clean the stale entry, but it must not rebind the interest
     * registration to its own thread. */
    int done_pipe[2];
    int release_pipe[2];
    CHECK_RET(pipe(done_pipe), 0, "pipe for the poller thread status");
    CHECK_RET(pipe(release_pipe), 0, "pipe for the poller thread release");
    struct poll_once_arg arg = {
        .epfd = epfd,
        .result = -1,
        .done_wr = done_pipe[1],
        .release_rd = release_pipe[0],
    };
    pthread_t worker;
    CHECK_RET(pthread_create(&worker, NULL, poll_once, &arg), 0, "spawn the poller thread");
    char done = 0;
    CHECK_RET(read(done_pipe[0], &done, 1), 1, "the poller thread finished poll(epfd)");
    CHECK_RET(arg.result, 0, "poll(epfd) from another thread reports no stale readiness");

    struct epoll_event out[4];
    struct signal_arg sigarg = { .tgid = tgid, .tid = tid };
    pthread_t signaler;
    CHECK_RET(pthread_create(&signaler, NULL, signal_later, &sigarg), 0,
              "spawn the signaler thread");
    int n = epoll_wait(epfd, out, 4, 2000);
    CHECK_RET(pthread_join(signaler, NULL), 0, "join the signaler thread");
    char release = 'r';
    ssize_t ignored = write(release_pipe[1], &release, 1);
    (void)ignored;
    CHECK_RET(pthread_join(worker, NULL), 0, "join the poller thread");
    CHECK_RET(n, 1, "epoll_wait still receives the thread-directed signal");
    CHECK(n == 1 && (out[0].events & EPOLLIN) != 0, "the delivered event is EPOLLIN");
    CHECK_RET(drain_signalfd(sfd), 0, "drain the second signal");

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

    close(epfd);
    close(sfd);
    TEST_DONE();
}
