#include "test_framework.h"

#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <sys/syscall.h>
#include <unistd.h>

#define KCMP_FILE 0

static long compare_files(pid_t first, pid_t second, unsigned long first_fd,
                          unsigned long second_fd)
{
    return syscall(SYS_kcmp, first, second, KCMP_FILE, first_fd, second_fd);
}

struct thread_files {
    int independent;
    int duplicate;
    int ready[2];
    int release[2];
};

struct thread_ready {
    pid_t tid;
    int error;
};

static void *private_thread_files(void *argument)
{
    struct thread_files *files = argument;
    struct thread_ready ready = { .tid = (pid_t)syscall(SYS_gettid), .error = 0 };
    if (unshare(CLONE_FILES) != 0 ||
        dup2(files->independent, files->duplicate) != files->duplicate)
        ready.error = errno;
    if (write(files->ready[1], &ready, sizeof(ready)) != (ssize_t)sizeof(ready))
        return (void *)1;
    if (ready.error != 0)
        return (void *)1;
    char release;
    return read(files->release[0], &release, 1) == 1 ? NULL : (void *)1;
}

int test_kcmp(void)
{
    TEST_START("kcmp: open description identity in the caller's thread group");
    char path[] = "/tmp/kcmp-files-XXXXXX";
    int file = mkstemp(path);
    CHECK(file >= 0, "create comparison file");
    if (file < 0) {
        TEST_DONE();
    }
    int duplicate = dup(file);
    int independent = open(path, O_RDWR | O_CLOEXEC);
    unlink(path);
    CHECK(duplicate >= 0 && independent >= 0, "prepare shared and independent opens");
    if (duplicate < 0 || independent < 0)
        goto out;
    pid_t self = getpid();
    CHECK_RET(compare_files(self, self, file, file), 0, "one descriptor compares equal");
    CHECK_RET(compare_files(self, self, file, duplicate), 0, "dup shares the open description");
    long forward = compare_files(self, self, file, independent);
    long reverse = compare_files(self, self, independent, file);
    CHECK((forward == 1 && reverse == 2) || (forward == 2 && reverse == 1),
          "independent opens of one inode have opposite ordering");
    CHECK_RET(compare_files(self, self, file, independent), forward,
              "comparison order remains stable while descriptions are alive");
    CHECK_RET(compare_files(self, self, (unsigned long)file | (1UL << 32), duplicate),
              0, "file indices truncate to unsigned int");
    CHECK_ERR(compare_files(self, self, UINT_MAX, duplicate), EBADF, "invalid file descriptor");
    CHECK_ERR(syscall(SYS_kcmp, self, self, 999, UINT_MAX, UINT_MAX), EINVAL,
              "type is checked before descriptors");
    CHECK_ERR(syscall(SYS_kcmp, -1, self, 999, UINT_MAX, UINT_MAX), ESRCH,
              "task lookup precedes type and descriptor checks");
    CHECK_ERR(compare_files(0, self, file, duplicate), ESRCH, "zero is not the current PID");

    struct thread_files files = { .independent = independent, .duplicate = duplicate,
                                  .ready = {-1, -1}, .release = {-1, -1} };
    int pipes = pipe(files.ready) == 0 && pipe(files.release) == 0;
    CHECK(pipes, "prepare thread synchronization pipes");
    if (pipes) {
        pthread_t thread;
        int started = pthread_create(&thread, NULL, private_thread_files, &files) == 0;
        CHECK(started, "start a thread with a private file table");
        if (started) {
            struct thread_ready ready;
            ssize_t received = read(files.ready[0], &ready, sizeof(ready));
            CHECK(received == (ssize_t)sizeof(ready) && ready.error == 0,
                  "thread publishes its private table before comparison");
            if (received == (ssize_t)sizeof(ready) && ready.error == 0) {
                long remote = compare_files(self, ready.tid, file, duplicate);
                long reversed = compare_files(ready.tid, self, duplicate, file);
                CHECK((remote == 1 && reversed == 2) || (remote == 2 && reversed == 1),
                      "remote TID selects that thread's actual private file table");
                CHECK_RET(compare_files(self, self, file, duplicate), 0,
                          "private thread replacement leaves the caller's dup unchanged");
            }
            CHECK_RET(write(files.release[1], "x", 1), 1, "release comparison thread");
            void *result = (void *)1;
            int joined = pthread_join(thread, &result);
            CHECK(joined == 0 && result == NULL, "comparison thread exits cleanly");
        }
    }
    for (size_t i = 0; i < 2; ++i) {
        if (files.ready[i] >= 0) close(files.ready[i]);
        if (files.release[i] >= 0) close(files.release[i]);
    }
out:
    if (independent >= 0) close(independent);
    if (duplicate >= 0) close(duplicate);
    close(file);
    TEST_DONE();
}
