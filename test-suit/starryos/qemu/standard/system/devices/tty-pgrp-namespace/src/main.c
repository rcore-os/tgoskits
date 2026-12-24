#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sched.h>
#include <signal.h>
#include <string.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

/*
 * The system test runner gives each case its own PID namespace, so a foreground
 * group reported from the root namespace comes back as a number this process
 * never used.
 */
/*
 * The shared /dev/pts table holds sixteen indices for the whole suite, so this
 * case allocates from an instance of its own.
 */
static int open_private_master(const char *mountpoint)
{
    char ptmx[PATH_MAX];
    int n = snprintf(ptmx, sizeof(ptmx), "%s/ptmx", mountpoint);
    if (n < 0 || (size_t)n >= sizeof(ptmx)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    return open(ptmx, O_RDWR | O_NOCTTY);
}

static char slave_name[PATH_MAX];

/*
 * Linux answers tiocgpgrp() with pid_vnr(), which is 0 for a group the caller's
 * namespace cannot name; it does not report an error.
 */
static void group_outside_the_namespace_reads_as_zero(int slave)
{
    fflush(stdout);
    int failed_before = __fail;
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork the process that enters a new PID namespace");
        return;
    }
    if (child == 0) {
        if (unshare(CLONE_NEWPID) != 0) {
            _exit(12);
        }
        pid_t inner = fork();
        if (inner < 0) {
            _exit(15);
        }
        if (inner == 0) {
            CHECK_RET(tcgetpgrp(slave), 0, "a foreground group this namespace cannot name reads as 0");
            CHECK_RET(tcgetsid(slave), 0, "a session this namespace cannot name reads as 0");
            fflush(stdout);
            _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : __fail > failed_before);
        }
        int inner_status = 0;
        if (waitpid(inner, &inner_status, 0) != inner) {
            _exit(13);
        }
        _exit(WIFEXITED(inner_status) ? WEXITSTATUS(inner_status) : 14);
    }
    int status = 0;
    pid_t reaped;
    do {
        reaped = waitpid(child, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    CHECK_RET(reaped, child, "the nested namespace runs to the end");
    CHECK(reaped == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the terminal reports 0 to a namespace that cannot name the group");
}

static void session_with_the_terminal(void)
{
    /* A session leader's own group is orphaned, so writing the terminal from
     * the background would fail; ignoring SIGTTOU is what shells do. */
    signal(SIGTTOU, SIG_IGN);
    int session = setsid() > 0;
    CHECK(session, "start a session without a controlling terminal");
    if (!session)
        return;
    int slave = open(slave_name, O_RDWR | O_NOCTTY);
    CHECK(slave >= 0, "open the slave");
    if (slave < 0)
        return;
    int acquired = ioctl(slave, TIOCSCTTY, 0) == 0;
    CHECK(acquired, "make it the controlling terminal");
    if (!acquired)
        goto close_slave;
    CHECK_RET(tcgetsid(slave), getsid(0), "tcgetsid reports the session in the caller's PID namespace");
    CHECK_RET(tcgetpgrp(slave), getpgrp(), "the session leader's group is in the foreground");
    CHECK_RET(tcsetpgrp(slave, getpgrp()), 0, "set the foreground group to this one");
    CHECK_RET(tcgetpgrp(slave), getpgrp(), "reading it back gives the same number");

    int ready[2];
    int pipe_result = pipe(ready);
    CHECK_RET(pipe_result, 0, "pipe for the child");
    if (pipe_result != 0)
        goto close_slave;
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork the child that takes the terminal");
        CHECK_CLEANUP(close(ready[1]) == 0, "close child readiness write end after fork failure");
        CHECK_CLEANUP(close(ready[0]) == 0, "close child readiness read end after fork failure");
        goto close_slave;
    }
    if (child == 0) {
        close(ready[0]);
        setpgid(0, 0);
        char byte = 'r';
        if (write(ready[1], &byte, 1) != 1)
            _exit(11);
        pause();
        _exit(0);
    }
    CHECK_CLEANUP(close(ready[1]) == 0, "close child readiness write end");
    char byte = 0;
    ssize_t bytes = read(ready[0], &byte, 1);
    CHECK(bytes == 1, "the child joined its own group");
    CHECK_CLEANUP(close(ready[0]) == 0, "close ready pipe read end");
    if (bytes != 1 || __cleanup_failure)
        goto stop_child;

    CHECK_RET(tcsetpgrp(slave, child), 0, "hand the terminal to the child's group");
    CHECK_RET(tcgetpgrp(slave), child, "the terminal reports the child's group");
    CHECK_RET(getpgid(child), child, "getpgid agrees with what the terminal reports");
    CHECK_CLEANUP(tcsetpgrp(slave, getpgrp()) == 0, "take the terminal back");
    errno = 0;
    CHECK_CLEANUP(tcgetpgrp(slave) == getpgrp(), "read back the terminal foreground group");
    if (!__cleanup_failure)
        group_outside_the_namespace_reads_as_zero(slave);
stop_child:
    CHECK_CLEANUP(kill(child, SIGKILL) == 0, "stop the terminal child");
    int status = 0;
    pid_t reaped;
    do {
        reaped = waitpid(child, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    CHECK_CLEANUP(reaped == child, "reap the terminal child");

close_slave:
    CHECK_CLEANUP(close(slave) == 0, "close private pty slave");
}

int main(void)
{
    TEST_START("tty job control ids use the caller's PID namespace");

    char mountpoint[PATH_MAX];
    if (test_workspace_path(mountpoint, sizeof(mountpoint), "pts") != 0) {
        CHECK(0, "resolve private devpts mountpoint");
        TEST_DONE();
    }
    if (mkdir(mountpoint, 0755) != 0) {
        CHECK(0, "create private devpts mountpoint");
        TEST_DONE();
    }
    if (mount("none", mountpoint, "devpts", 0,
              "newinstance,mode=0620,gid=5,ptmxmode=0666") != 0) {
        CHECK(0, "mount private devpts instance");
        goto remove_mountpoint;
    }
    int master = open_private_master(mountpoint);
    if (master < 0) {
        CHECK(0, "allocate a pty from a private devpts instance");
        goto unmount_devpts;
    }
    unsigned int number = 0;
    int unlock = 0;
    int allocated = ioctl(master, TIOCGPTN, &number) == 0 &&
                    ioctl(master, TIOCSPTLCK, &unlock) == 0;
    CHECK(allocated, "allocate a pty from a private devpts instance");
    if (!allocated)
        goto close_master;
    int n = snprintf(slave_name, sizeof(slave_name), "%s/%u", mountpoint, number);
    if (n < 0 || (size_t)n >= sizeof(slave_name)) {
        CHECK(0, "build private pty slave path");
        goto close_master;
    }

    fflush(stdout);
    int failed_before = __fail;
    pid_t leader = fork();
    if (leader < 0) {
        CHECK(0, "fork the session leader");
        goto close_master;
    }
    if (leader == 0) {
        CHECK_CLEANUP(close(master) == 0, "close the session leader's copy of the pty master");
        session_with_the_terminal();
        fflush(stdout);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : __fail > failed_before);
    }
    int status = 0;
    pid_t reaped;
    do {
        reaped = waitpid(leader, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    CHECK_CLEANUP(reaped == leader, "reap the tty session leader");
    errno = 0;
    CHECK_CLEANUP(reaped != leader || !WIFEXITED(status) ||
                  WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                  "verify session leader cleanup succeeded");
    CHECK(reaped == leader && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the session's checks all passed");

close_master:
    CHECK_CLEANUP(close(master) == 0, "close private pty master");
unmount_devpts:
    CHECK_CLEANUP(umount(mountpoint) == 0, "unmount private devpts");
remove_mountpoint:
    CHECK_CLEANUP(rmdir(mountpoint) == 0, "remove private devpts mountpoint");
    TEST_DONE();
}
