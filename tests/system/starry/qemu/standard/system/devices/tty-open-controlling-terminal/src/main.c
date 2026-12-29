#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <signal.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static char pts_dir[PATH_MAX];
static char ptmx[PATH_MAX + sizeof("/ptmx")];

/* Each open pty costs a devpts index, so the cases share as few as possible. */
static char slave_name[PATH_MAX + 16];
/* Children inherit the master, so they can type on the terminal they acquire. */
static int shared_master = -1;

/*
 * The shared /dev/pts table holds sixteen indices for the whole suite, so this
 * case allocates from an instance of its own.
 */
static int open_private_master(char *slave, size_t len)
{
    int master = open(ptmx, O_RDWR | O_NOCTTY);
    if (master < 0) {
        return -1;
    }
    unsigned int number = 0;
    int unlock = 0;
    if (ioctl(master, TIOCGPTN, &number) != 0 || ioctl(master, TIOCSPTLCK, &unlock) != 0) {
        CHECK_CLEANUP(close(master) == 0, "close tty master descriptor");
        return -1;
    }
    snprintf(slave, len, "%s/%u", pts_dir, number);
    return master;
}

static int open_pty(void)
{
    int master = open_private_master(slave_name, sizeof(slave_name));
    CHECK(master >= 0, "allocate a pty from a private devpts instance");
    return master;
}

/* Runs body in a forked child; the child's failed checks fail the named check here. */
static int reap_child(pid_t child, const char *message)
{
    int status = 0;
    pid_t reaped;
    do {
        reaped = waitpid(child, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    CHECK_CLEANUP(reaped == child, "reap owned tty child");
    if (reaped != child)
        return 0;
    errno = 0;
    CHECK_CLEANUP(!WIFEXITED(status) || WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                  "verify tty child cleanup succeeded");
    int completed = WIFEXITED(status) && WEXITSTATUS(status) == 0;
    CHECK(completed, message);
    return completed;
}

static void in_child(const char *name, int new_session, void (*body)(void))
{
    fflush(stdout);
    int failed_before = __fail;
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, name);
        return;
    }
    if (child == 0) {
        int ready = !new_session || setsid() > 0;
        CHECK(ready, "prepare the child session");
        if (ready)
            body();
        fflush(stdout);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : __fail > failed_before);
    }
    reap_child(child, name);
}

static void no_terminal_dev_tty_fails_enxio(void)
{
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "/dev/tty without a controlling terminal fails ENXIO");
}

static void notty_without_terminal_returns_enotty(void)
{
    int slave = open(slave_name, O_RDWR | O_NOCTTY);
    CHECK(slave >= 0, "open a tty without acquiring it");
    if (slave < 0)
        return;
    CHECK_ERR(ioctl(slave, TIOCNOTTY, 0), ENOTTY,
              "TIOCNOTTY on a tty that is not this process's controlling terminal fails ENOTTY");
    CHECK_CLEANUP(close(slave) == 0, "close tty slave descriptor");
}

static void session_leader_notty_detaches_session(void)
{
    signal(SIGHUP, SIG_IGN);
    int slave = open(slave_name, O_RDWR | O_NOCTTY);
    CHECK(slave >= 0, "open the tty before TIOCSCTTY");
    if (slave < 0)
        return;
    int acquired = ioctl(slave, TIOCSCTTY, 0) == 0;
    CHECK(acquired, "session leader acquires the tty explicitly");
    if (!acquired) {
        CHECK_CLEANUP(close(slave) == 0, "close PTY slave after acquisition failure");
        return;
    }
    CHECK_RET(syscall(SYS_ioctl, slave, TIOCSCTTY, 0), 0,
              "explicit acquisition of the same terminal is idempotent");
    int current = open("/dev/tty", O_RDWR);
    CHECK(current >= 0, "the session leader sees its controlling terminal");
    if (current >= 0)
        CHECK_CLEANUP(close(current) == 0, "close tty current descriptor");
    CHECK_RET(ioctl(slave, TIOCNOTTY, 0), 0,
              "session leader detaches its controlling terminal");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO,
               "detaching the terminal makes /dev/tty unavailable");
    CHECK_CLEANUP(close(slave) == 0, "close tty slave descriptor");
}

static void non_session_leader_notty_detaches_only_itself(void)
{
    signal(SIGHUP, SIG_IGN);
    int slave = open(slave_name, O_RDWR | O_NOCTTY);
    CHECK(slave >= 0, "open the tty for the session");
    if (slave < 0)
        return;
    int acquired = ioctl(slave, TIOCSCTTY, 0) == 0;
    CHECK(acquired, "session leader acquires the tty for the non-leader check");
    if (!acquired) {
        CHECK_CLEANUP(close(slave) == 0, "close PTY slave after acquisition failure");
        return;
    }

    fflush(stdout);
    int failed_before = __fail;
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork a non-session leader");
        CHECK_CLEANUP(close(slave) == 0, "close tty slave descriptor");
        return;
    }
    if (child == 0) {
        CHECK_RET(ioctl(slave, TIOCNOTTY, 0), 0,
                  "a non-session leader detaches its own controlling terminal");
        CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO,
                   "the detaching non-session leader loses /dev/tty");
        fflush(stdout);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : __fail > failed_before);
    }
    reap_child(child, "the non-session leader's checks pass");
    int current = open("/dev/tty", O_RDWR);
    CHECK(current >= 0, "the session leader retains the controlling terminal");
    if (current >= 0)
        CHECK_CLEANUP(close(current) == 0, "close tty current descriptor");
    CHECK_CLEANUP(close(slave) == 0, "close tty slave descriptor");
}

static void noctty_open_does_not_acquire(void)
{
    CHECK(open(slave_name, O_RDWR | O_NOCTTY) >= 0, "open the slave with O_NOCTTY");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "O_NOCTTY leaves the session without a terminal");
}

static void write_only_open_does_not_acquire(void)
{
    CHECK(open(slave_name, O_WRONLY) >= 0, "open the slave write-only");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "a write-only open does not acquire the terminal");
}

/* Linux reserves the descriptor before tty_open() runs, so an open refused
 * for want of one leaves the session without a terminal. */
static void emfile_open_does_not_acquire(void)
{
    int lowest_free = dup(0);
    CHECK(lowest_free >= 0, "find the lowest free descriptor");
    if (lowest_free < 0)
        return;
    CHECK_CLEANUP(close(lowest_free) == 0, "close tty lowest_free descriptor");
    struct rlimit saved;
    int ret = getrlimit(RLIMIT_NOFILE, &saved);
    CHECK(ret == 0, "read RLIMIT_NOFILE");
    if (ret != 0)
        return;
    struct rlimit full = saved;
    full.rlim_cur = (rlim_t)lowest_free;
    ret = setrlimit(RLIMIT_NOFILE, &full);
    CHECK(ret == 0, "leave no descriptor free");
    if (ret != 0)
        return;
    CHECK_ERR(open(slave_name, O_RDWR), EMFILE, "opening the slave fails with EMFILE");
    CHECK_CLEANUP(setrlimit(RLIMIT_NOFILE, &saved) == 0, "restore RLIMIT_NOFILE");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "the refused open left the session without a terminal");
}

static void master_open_does_not_acquire(void)
{
    int master = open(ptmx, O_RDWR);
    CHECK(master >= 0, "open a pty master");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "a pty master never becomes the controlling terminal");
    if (master >= 0)
        CHECK_CLEANUP(close(master) == 0, "close tty master descriptor");
}

static void opener_in_child(void)
{
    CHECK(open(slave_name, O_RDWR) >= 0, "a process that is not a session leader opens the slave");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "only a session leader acquires a terminal by opening it");
}

static void non_leader_does_not_acquire(void)
{
    in_child("non-leader opener", 0, opener_in_child);
}

static void second_session_opener(void)
{
    int slave = open(slave_name, O_RDWR);
    CHECK(slave >= 0, "a second session opens the same slave");
    if (slave < 0)
        return;
    CHECK_ERR(syscall(SYS_ioctl, slave, TIOCSCTTY, 0), EPERM,
              "another session cannot acquire an owned terminal");
    if (slave >= 0) CHECK_CLEANUP(close(slave) == 0, "close tty slave descriptor");
    CHECK_ERR(open("/dev/tty", O_RDWR), ENXIO, "a terminal owned by another session is not taken over");
}

/* The sequence xterm runs in its child: open the slave by name, then /dev/tty. */
static void leader_open_acquires(void)
{
    int slave = open(slave_name, O_RDWR);
    CHECK(slave >= 0, "a session leader opens the slave without O_NOCTTY");
    if (slave < 0)
        return;
    CHECK_RET(syscall(SYS_ioctl, slave, TIOCSCTTY, 0), 0,
              "explicit acquisition after automatic acquisition succeeds");
    int tty = open("/dev/tty", O_RDWR);
    CHECK(tty >= 0, "/dev/tty opens the acquired terminal");
    if (tty < 0)
        goto close_slave;
    CHECK_RET(write(tty, "ok\n", 3), 3, "write through /dev/tty");
    /* Reading is what a background process group is refused, so it shows this group is in the foreground. */
    CHECK_RET(write(shared_master, "in\n", 3), 3, "type a line on the master");
    struct pollfd pfd = {.fd = tty, .events = POLLIN};
    int ready = poll(&pfd, 1, 5000);
    CHECK(ready == 1 && (pfd.revents & POLLIN), "the typed line is readable on the terminal");
    if (ready != 1 || !(pfd.revents & POLLIN))
        goto close_tty;
    char line[8] = {0};
    CHECK_RET(read(tty, line, sizeof(line) - 1), 3, "the session reads the typed line from its terminal");
    int sync_pipe[2];
    int barrier = pipe(sync_pipe);
    CHECK_RET(barrier, 0, "create a foreground-group lifetime barrier");
    if (barrier < 0) goto close_tty;
    fflush(stdout);
    pid_t foreground = fork();
    CHECK(foreground >= 0, "fork another foreground group");
    if (foreground == 0) {
        CHECK_CLEANUP(close(sync_pipe[1]) == 0, "close foreground child pipe write end");
        char byte;
        int received = read(sync_pipe[0], &byte, 1) == 1;
        CHECK_CLEANUP(close(sync_pipe[0]) == 0, "close foreground child pipe read end");
        fflush(stdout);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : !received);
    }
    if (foreground < 0) {
        CHECK_CLEANUP(close(sync_pipe[1]) == 0, "close foreground barrier write end");
        CHECK_CLEANUP(close(sync_pipe[0]) == 0, "close foreground barrier read end");
        goto close_tty;
    }
    if (foreground > 0) {
        CHECK_CLEANUP(close(sync_pipe[0]) == 0, "close tty sync_pipe[0] descriptor");
        CHECK_RET(setpgid(foreground, foreground), 0, "give the child its own process group");
        signal(SIGTTOU, SIG_IGN);
        CHECK_RET(ioctl(slave, TIOCSPGRP, &foreground), 0, "put the child group in the foreground");
        CHECK_RET(syscall(SYS_ioctl, slave, TIOCSCTTY, 0), 0,
                  "reacquire while another group is in the foreground");
        pid_t observed = 0;
        CHECK_RET(ioctl(slave, TIOCGPGRP, &observed), 0, "read the foreground group after reacquisition");
        CHECK(observed == foreground, "idempotent acquisition preserves the foreground group");
        pid_t original = getpgrp();
        CHECK_CLEANUP(ioctl(slave, TIOCSPGRP, &original) == 0, "restore the original foreground group");
        errno = 0;
        CHECK_CLEANUP(tcgetpgrp(slave) == original, "read back the original foreground group");
        CHECK_RET(write(sync_pipe[1], "x", 1), 1, "let the child group exit");
        CHECK_CLEANUP(close(sync_pipe[1]) == 0, "close tty sync_pipe[1] descriptor");
        reap_child(foreground, "foreground child completed");
    }
    char other_name[sizeof(slave_name)] = {0};
    int other_master = open_private_master(other_name, sizeof(other_name));
    CHECK(other_master >= 0, "allocate a different unowned terminal");
    if (other_master < 0)
        goto close_tty;
    int other_slave = open(other_name, O_RDWR | O_NOCTTY);
    CHECK(other_slave >= 0, "open the different terminal without acquiring it");
    if (other_slave >= 0)
        CHECK_ERR(syscall(SYS_ioctl, other_slave, TIOCSCTTY, 0), EPERM,
              "a session with a terminal cannot acquire a different terminal");
    if (other_slave >= 0) CHECK_CLEANUP(close(other_slave) == 0, "close tty other_slave descriptor");
    if (other_master >= 0) CHECK_CLEANUP(close(other_master) == 0, "close tty other_master descriptor");
    in_child("second session", 1, second_session_opener);
    int current = open("/dev/tty", O_RDWR);
    CHECK(current >= 0, "the terminal still belongs to this session");
    if (current >= 0)
        CHECK_CLEANUP(close(current) == 0, "close current tty descriptor");
close_tty:
    CHECK_CLEANUP(close(tty) == 0, "close controlling tty descriptor");
close_slave:
    CHECK_CLEANUP(close(slave) == 0, "close controlling PTY slave");
}

int main(void)
{
    TEST_START("opening and detaching a tty follows Linux job-control semantics");

    in_child("no controlling terminal", 1, no_terminal_dev_tty_fails_enxio);

    if (test_workspace_path(pts_dir, sizeof(pts_dir), "tty-pts") != 0 ||
        mkdir(pts_dir, 0755) != 0) {
        CHECK(0, "create private tty mountpoint");
        TEST_DONE();
    }
    snprintf(ptmx, sizeof(ptmx), "%s/ptmx", pts_dir);
    int mounted = mount("none", pts_dir, "devpts", 0,
                        "newinstance,mode=0620,gid=5,ptmxmode=0666") == 0;
    CHECK(mounted, "mount private tty devpts");
    if (!mounted)
        goto cleanup;

    shared_master = open_pty();
    if (shared_master < 0)
        goto cleanup;
    in_child("TIOCNOTTY without a terminal", 1, notty_without_terminal_returns_enotty);
    if (__cleanup_failure) goto cleanup;
    in_child("session leader TIOCNOTTY", 1, session_leader_notty_detaches_session);
    if (__cleanup_failure) goto cleanup;
    in_child("non-session leader TIOCNOTTY", 1, non_session_leader_notty_detaches_only_itself);
    if (__cleanup_failure) goto cleanup;
    in_child("O_NOCTTY", 1, noctty_open_does_not_acquire);
    if (__cleanup_failure) goto cleanup;
    in_child("write-only open", 1, write_only_open_does_not_acquire);
    if (__cleanup_failure) goto cleanup;
    in_child("EMFILE open", 1, emfile_open_does_not_acquire);
    if (__cleanup_failure) goto cleanup;
    in_child("pty master", 1, master_open_does_not_acquire);
    if (__cleanup_failure) goto cleanup;
    in_child("leader acquires", 1, leader_open_acquires);
    if (__cleanup_failure) goto cleanup;

    char buf[32] = {0};
    struct pollfd pfd = {.fd = shared_master, .events = POLLIN};
    int ready = poll(&pfd, 1, 5000);
    CHECK(ready == 1 && (pfd.revents & POLLIN), "the master has what the child wrote");
    if (ready != 1 || !(pfd.revents & POLLIN))
        goto cleanup;
    CHECK(read(shared_master, buf, sizeof(buf) - 1) > 0 && strstr(buf, "ok") != NULL, "the master reads it");
    CHECK_CLEANUP(close(shared_master) == 0, "close initial PTY master");
    shared_master = -1;
    if (__cleanup_failure)
        goto cleanup;

    int other = open_pty();
    if (other >= 0) {
        in_child("not a session leader", 1, non_leader_does_not_acquire);
        CHECK_CLEANUP(close(other) == 0, "close second PTY master");
    }

cleanup:
    if (shared_master >= 0)
        CHECK_CLEANUP(close(shared_master) == 0, "close remaining PTY master");
    if (mounted)
        CHECK_CLEANUP(umount(pts_dir) == 0, "unmount private tty devpts");
    CHECK_CLEANUP(rmdir(pts_dir) == 0, "remove private tty mountpoint");

    TEST_DONE();
}
