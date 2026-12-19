#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct thread_sync {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    pthread_cond_t done;
    pid_t tid;
    int should_exit;
};

static int fail(const char *msg)
{
    printf("FAIL: %s: errno=%d (%s)\n", msg, errno, strerror(errno));
    return 1;
}

static pid_t raw_gettid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static void *worker_main(void *arg)
{
    struct thread_sync *sync = arg;
    pid_t tid = raw_gettid();

    pthread_mutex_lock(&sync->lock);
    sync->tid = tid;
    pthread_cond_signal(&sync->ready);
    while (!sync->should_exit) {
        pthread_cond_wait(&sync->done, &sync->lock);
    }
    pthread_mutex_unlock(&sync->lock);
    return NULL;
}

static int read_status_value(pid_t tid, const char *key)
{
    char path[128];
    snprintf(path, sizeof(path), "/proc/self/task/%ld/status", (long)tid);

    FILE *file = fopen(path, "r");
    if (file == NULL) {
        return -1;
    }

    char line[256];
    int value = -1;
    while (fgets(line, sizeof(line), file) != NULL) {
        if (sscanf(line, "Tgid:\t%d", &value) == 1 && strcmp(key, "Tgid") == 0) {
            fclose(file);
            return value;
        }
        if (sscanf(line, "Pid:\t%d", &value) == 1 && strcmp(key, "Pid") == 0) {
            fclose(file);
            return value;
        }
    }

    fclose(file);
    errno = ENOENT;
    return -1;
}

static void stop_worker(struct thread_sync *sync, pthread_t worker)
{
    pthread_mutex_lock(&sync->lock);
    sync->should_exit = 1;
    pthread_cond_signal(&sync->done);
    pthread_mutex_unlock(&sync->lock);
    pthread_join(worker, NULL);
}

static int check_syscall_snapshot(void)
{
    char line[256];
    int self = open("/proc/self/syscall", O_RDONLY);
    if (self < 0) {
        return fail("open /proc/self/syscall");
    }
    long nr;
    unsigned long args[6], sp, pc;
    ssize_t n = syscall(SYS_read, self, line, sizeof(line) - 1, 0UL, 0UL, 0UL);
    close(self);
    if (n <= 0) {
        return fail("read /proc/self/syscall");
    }
    line[n] = '\0';
    if (sscanf(line, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &nr, &args[0],
               &args[1], &args[2], &args[3], &args[4], &args[5], &sp, &pc) != 9 ||
        nr != SYS_read || args[0] != (unsigned long)self ||
        args[1] != (unsigned long)line || args[2] != sizeof(line) - 1 || !sp || !pc) {
        printf("FAIL: unexpected self syscall snapshot: %s\n", line);
        return 1;
    }

    int data[2];
    unsigned char byte;
    if (pipe(data) < 0) {
        return fail("create snapshot test pipe");
    }
    pid_t child = fork();
    if (child == 0) {
        close(data[1]);
        _exit(syscall(SYS_read, data[0], &byte, 1UL, 4UL, 5UL, 6UL) != 1);
    }
    close(data[0]);
    if (child < 0) {
        close(data[1]);
        return fail("fork snapshot target");
    }

    int result = 1;
    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    int file = open(path, O_RDONLY);
    if (file < 0) {
        fail("open child syscall snapshot");
        goto release_child;
    }
    for (int attempt = 0; attempt < 3000; ++attempt) {
        if (lseek(file, 0, SEEK_SET) < 0 || (n = read(file, line, sizeof(line) - 1)) <= 0) {
            fail("read child syscall snapshot");
            goto close_snapshot;
        }
        line[n] = '\0';
        if (strcmp(line, "running\n") == 0) {
            usleep(1000);
            continue;
        }
        if (sscanf(line, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &nr, &args[0],
                   &args[1], &args[2], &args[3], &args[4], &args[5], &sp, &pc) == 9 &&
            nr == SYS_read && args[0] == (unsigned long)data[0] &&
            args[1] == (unsigned long)&byte && args[2] == 1 &&
            args[3] == 4 && args[4] == 5 && args[5] == 6 && sp && pc) {
            result = 0;
        } else {
            printf("FAIL: unexpected blocked child snapshot: %s\n", line);
        }
        break;
    }
    if (strcmp(line, "running\n") == 0) {
        puts("FAIL: child never entered its blocking read");
    }
    if (result == 0 && geteuid() == 0) {
        pid_t reader = fork();
        if (reader == 0) {
            if (setgid(65534) < 0 || setuid(65534) < 0 || lseek(file, 0, SEEK_SET) < 0) {
                _exit(1);
            }
            _exit(!(read(file, line, sizeof(line)) == -1 && errno == EPERM));
        }
        int status;
        if (reader < 0 || waitpid(reader, &status, 0) != reader ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            puts("FAIL: inherited syscall fd exposed registers to an unauthorized reader");
            result = 1;
        }
    }
close_snapshot:
    close(file);
release_child:
    if (write(data[1], "x", 1) != 1) {
        result = fail("release snapshot target");
    }
    close(data[1]);
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        result = fail("wait for snapshot target");
    }
    if (result == 0) {
        puts("PASS: proc syscall snapshots and read permissions");
    }
    return result;
}

int main(void)
{
    struct thread_sync sync = {
        .lock = PTHREAD_MUTEX_INITIALIZER,
        .ready = PTHREAD_COND_INITIALIZER,
        .done = PTHREAD_COND_INITIALIZER,
        .tid = 0,
        .should_exit = 0,
    };
    pthread_t worker;

    if (pthread_create(&worker, NULL, worker_main, &sync) != 0) {
        return fail("pthread_create");
    }

    pthread_mutex_lock(&sync.lock);
    while (sync.tid == 0) {
        pthread_cond_wait(&sync.ready, &sync.lock);
    }
    pid_t worker_tid = sync.tid;
    pthread_mutex_unlock(&sync.lock);

    int tgid = read_status_value(worker_tid, "Tgid");
    int pid = read_status_value(worker_tid, "Pid");
    if (tgid < 0 || pid < 0) {
        int saved_errno = errno;
        stop_worker(&sync, worker);
        errno = saved_errno;
        return fail("read /proc/self/task/<tid>/status");
    }

    pid_t process_pid = getpid();
    if (tgid != process_pid) {
        printf("FAIL: expected task status Tgid %ld, got %d\n", (long)process_pid, tgid);
        stop_worker(&sync, worker);
        return 1;
    }
    if (pid != worker_tid) {
        printf("FAIL: expected task status Pid %ld, got %d\n", (long)worker_tid, pid);
        stop_worker(&sync, worker);
        return 1;
    }

    stop_worker(&sync, worker);
    if (check_syscall_snapshot() != 0) {
        return 1;
    }

    printf("DONE: 2 pass, 0 fail\n");
    return 0;
}
