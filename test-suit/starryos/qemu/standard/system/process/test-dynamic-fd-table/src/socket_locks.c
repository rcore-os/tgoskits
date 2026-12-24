#include "test_framework.h"
#include <fcntl.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <string.h>
#include <errno.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <time.h>

static void query_socket_lock_from_child(const int pair[2], int expect_conflict)
{
    pid_t child = fork();
    if (child == 0) {
        struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_END};
        int rc = fcntl(pair[0], F_SETLK, &lock);
        int expected = expect_conflict ? rc == -1 && (errno == EAGAIN || errno == EACCES)
                                       : rc == 0;
        _exit(expected && fcntl(pair[1], F_SETLK, &lock) == 0 ? 0 : 1);
    }

    int status;
    CHECK(child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "POSIX locks follow socket inode identity across fork");
}

static void check_socket_identity(int fd, ino_t inode)
{
    struct stat status = {0};
    CHECK_RET(fstat(fd, &status), 0, "stat a socket descriptor");
    CHECK(status.st_ino == inode && inode != 0, "socket inode identity is stable");
    char path[64], expected[64], target[128];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    int length = snprintf(expected, sizeof(expected), "socket:[%llu]", (unsigned long long)inode);
    ssize_t count = readlink(path, target, sizeof(target));
    CHECK(count == length && memcmp(target, expected, (size_t)length) == 0,
          "proc-fd socket link agrees with fstat inode");
}

static int child_is_sleeping(pid_t child)
{
    char path[64], content[512];
    snprintf(path, sizeof(path), "/proc/%d/stat", child);
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t count = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (count <= 0) return 0;
    content[count] = 0;
    char *name_end = strrchr(content, ')');
    return name_end && name_end[1] == ' ' && name_end[2] == 'S';
}

static long long monotonic_millis(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) < 0)
        return -1;
    return (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static int read_waiter_marker(int fd, char expected)
{
    struct pollfd event = {.fd = fd, .events = POLLIN};
    char marker;
    return poll(&event, 1, 3000) == 1 && (event.revents & POLLIN) &&
           read(fd, &marker, 1) == 1 && marker == expected;
}

static int waiter_is_parked(pid_t child, int completed)
{
    struct pollfd event = {.fd = completed, .events = POLLIN};
    long long start = monotonic_millis();
    if (start < 0)
        return 0;
    for (;;) {
        event.revents = 0;
        if (poll(&event, 1, 0) != 0)
            return 0;
        int sleeping = child_is_sleeping(child);
        event.revents = 0;
        if (poll(&event, 1, 0) != 0)
            return 0;
        if (sleeping)
            return 1;
        long long now = monotonic_millis();
        if (now < 0 || now - start >= 3000)
            return 0;
        sched_yield();
    }
}

static void check_blocked_record_lock(int fd)
{
    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    int held = fcntl(fd, F_SETLK, &lock);
    CHECK_RET(held, 0, "hold the record lock before starting its waiter");
    if (held < 0)
        return;
    int ready[2];
    int pipe_result = pipe(ready);
    CHECK_RET(pipe_result, 0, "create record-lock entry and completion pipe");
    if (pipe_result < 0) {
        lock.l_type = F_UNLCK;
        fcntl(fd, F_SETLK, &lock);
        return;
    }
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork record-lock waiter");
        close(ready[0]);
        close(ready[1]);
        lock.l_type = F_UNLCK;
        fcntl(fd, F_SETLK, &lock);
        return;
    }
    if (child == 0) {
        close(ready[0]);
        /* No close, logging or other blocking call may separate this marker
         * from F_SETLKW: the parent uses sleeping state to prove contention. */
        int ok = write(ready[1], "r", 1) == 1 && fcntl(fd, F_SETLKW, &lock) == 0;
        lock.l_type = F_UNLCK;
        ok = ok && fcntl(fd, F_SETLK, &lock) == 0 && write(ready[1], "a", 1) == 1;
        _exit(ok ? 0 : 1);
    }
    close(ready[1]);
    int entered = read_waiter_marker(ready[0], 'r');
    CHECK(entered, "record-lock waiter announces its blocking call");
    int blocked = entered && waiter_is_parked(child, ready[0]);
    CHECK(blocked, "record-lock waiter actually parks before the owner releases its lock");
    lock.l_type = F_UNLCK;
    int released = fcntl(fd, F_SETLK, &lock);
    CHECK_RET(released, 0, "release the record lock and wake its waiter");
    int completed = blocked && released == 0 && read_waiter_marker(ready[0], 'a');
    CHECK(completed, "record-lock waiter acquires and releases after the owner unlocks");
    if (!completed)
        kill(child, SIGKILL);
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "blocking record-lock waiter exits successfully");
    close(ready[0]);
}

static void test_socket_record_locks(void)
{
    int pair[2];
    int rc = socketpair(AF_UNIX, SOCK_DGRAM, 0, pair);
    CHECK_RET(rc, 0, "create a Unix socketpair for record locking");
    if (rc < 0)
        return;

    struct stat endpoints[2] = {{0}};
    CHECK_RET(fstat(pair[0], &endpoints[0]), 0, "stat first socketpair endpoint");
    CHECK_RET(fstat(pair[1], &endpoints[1]), 0, "stat second socketpair endpoint");
    CHECK(endpoints[0].st_ino != 0 && endpoints[1].st_ino != 0 &&
          endpoints[0].st_ino != endpoints[1].st_ino, "socketpair endpoint inodes differ");
    check_socket_identity(pair[0], endpoints[0].st_ino);
    check_socket_identity(pair[1], endpoints[1].st_ino);
    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_CUR};
    rc = fcntl(pair[0], F_SETLKW, &lock);
    CHECK_RET(rc, 0, "F_SETLKW locks a Unix socket inode");
    if (rc == 0) {
        query_socket_lock_from_child(pair, 1);
        int duplicate = dup(pair[0]);
        CHECK(duplicate >= 0, "duplicate socket descriptor");
        if (duplicate >= 0) {
            check_socket_identity(duplicate, endpoints[0].st_ino);
            close(duplicate);
            query_socket_lock_from_child(pair, 0);
        }
    }
    check_blocked_record_lock(pair[0]);
    close(pair[0]);
    close(pair[1]);
}


int test_socket_locks(void)
{
    TEST_START("test socket locks");
    test_socket_record_locks();
    TEST_DONE();
}
