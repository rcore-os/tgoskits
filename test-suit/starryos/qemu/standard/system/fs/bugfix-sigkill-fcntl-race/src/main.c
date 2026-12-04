#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define NUM_WORKERS 4
#define ROUNDS_PER_WORKER 512
#define REGION_SIZE 4096
#define WATCHDOG_MS 3000LL
#define LOCK_PATH "/var/tmp/sigkill_fcntl_repro.dat"

static long long elapsed_ms_since(const struct timespec *start)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        return WATCHDOG_MS;
    }
    return (long long)(now.tv_sec - start->tv_sec) * 1000LL +
           (long long)(now.tv_nsec - start->tv_nsec) / 1000000LL;
}

static int watchdog_pipe_eof(int fd, int w, int it, pid_t cpid)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0) {
        perror("clock_gettime");
        return -1;
    }

    for (;;) {
        long long rem = WATCHDOG_MS - elapsed_ms_since(&start);
        if (rem <= 0) {
            printf("WATCHDOG TIMEOUT: stage=pipe_eof w=%d it=%d cpid=%ld\n",
                   w, it, (long)cpid);
            fflush(stdout);
            return -1;
        }

        struct pollfd pfd;
        memset(&pfd, 0, sizeof(pfd));
        pfd.fd = fd;
        pfd.events = POLLIN;

        int pr = poll(&pfd, 1, (int)rem);
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            printf("FAIL | w=%d it=%d cpid=%ld | poll(pipe_eof) errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }
        if (pr == 0) {
            printf("WATCHDOG TIMEOUT: stage=pipe_eof w=%d it=%d cpid=%ld\n",
                   w, it, (long)cpid);
            fflush(stdout);
            return -1;
        }

        char buf[16];
        ssize_t nr = read(fd, buf, sizeof(buf));
        if (nr == 0) {
            return 0;
        }
        if (nr < 0 && errno == EINTR) {
            continue;
        }
        printf("FAIL | w=%d it=%d cpid=%ld | pipe_eof read=%zd revents=0x%x errno=%d (%s)\n",
               w, it, (long)cpid, nr, (unsigned)pfd.revents, errno, strerror(errno));
        fflush(stdout);
        return -1;
    }
}

static int watchdog_waitpid(pid_t cpid, int w, int it)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0) {
        perror("clock_gettime");
        return -1;
    }

    int spin = 0;
    for (;;) {
        int st = 0;
        pid_t wr = waitpid(cpid, &st, WNOHANG);
        if (wr == cpid) {
            if (!(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL)) {
                printf("FAIL | w=%d it=%d cpid=%ld | unexpected child status=0x%x\n",
                       w, it, (long)cpid, st);
                fflush(stdout);
                return -1;
            }
            return 0;
        }
        if (wr < 0) {
            if (errno == EINTR) {
                continue;
            }
            printf("FAIL | w=%d it=%d cpid=%ld | waitpid errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }

        if (elapsed_ms_since(&start) >= WATCHDOG_MS) {
            printf("WATCHDOG TIMEOUT: stage=waitpid w=%d it=%d cpid=%ld\n",
                   w, it, (long)cpid);
            fflush(stdout);
            return -1;
        }

        if (spin < 16) {
            spin++;
            sched_yield();
        } else {
            (void)poll(NULL, 0, 5);
        }
    }
}

static int set_lock(int fd, int cmd, short type, off_t offset, off_t len)
{
    struct flock fl;
    memset(&fl, 0, sizeof(fl));
    fl.l_type = type;
    fl.l_whence = SEEK_SET;
    fl.l_start = offset;
    fl.l_len = len;
    return fcntl(fd, cmd, &fl);
}

static int run_worker(int w)
{
    off_t offset = (off_t)w * REGION_SIZE;
    int wfd = open(LOCK_PATH, O_RDWR);
    if (wfd < 0) {
        printf("FAIL | w=%d | open(%s) errno=%d (%s)\n",
               w, LOCK_PATH, errno, strerror(errno));
        fflush(stdout);
        return 1;
    }

    if (set_lock(wfd, F_SETLK, F_WRLCK, offset, REGION_SIZE) != 0) {
        printf("FAIL | w=%d | initial F_WRLCK errno=%d (%s)\n",
               w, errno, strerror(errno));
        fflush(stdout);
        close(wfd);
        return 1;
    }

    for (int it = 0; it < ROUNDS_PER_WORKER; it++) {
        int c2p[2];
        if (pipe(c2p) != 0) {
            printf("FAIL | w=%d it=%d | pipe(c2p) errno=%d (%s)\n",
                   w, it, errno, strerror(errno));
            fflush(stdout);
            close(wfd);
            return 1;
        }

        pid_t cpid = fork();
        if (cpid < 0) {
            printf("FAIL | w=%d it=%d | fork errno=%d (%s)\n",
                   w, it, errno, strerror(errno));
            fflush(stdout);
            close(c2p[0]);
            close(c2p[1]);
            close(wfd);
            return 1;
        }

        if (cpid == 0) {
            close(c2p[0]);
            close(wfd);

            int cfd = open(LOCK_PATH, O_RDWR);
            if (cfd < 0) {
                _exit(2);
            }

            char k = 'K';
            ssize_t nw;
            do {
                nw = write(c2p[1], &k, 1);
            } while (nw < 0 && errno == EINTR);
            if (nw != 1) {
                _exit(3);
            }

            for (;;) {
                struct flock fl;
                memset(&fl, 0, sizeof(fl));
                fl.l_type = F_WRLCK;
                fl.l_whence = SEEK_SET;
                fl.l_start = offset;
                fl.l_len = REGION_SIZE;
                if (fcntl(cfd, F_SETLKW, &fl) == 0) {
                    _exit(4);
                }
                if (errno == EINTR) {
                    continue;
                }
                _exit(5);
            }
        }

        close(c2p[1]);

        char ch = 0;
        ssize_t nr;
        do {
            nr = read(c2p[0], &ch, 1);
        } while (nr < 0 && errno == EINTR);
        if (nr != 1 || ch != 'K') {
            printf("FAIL | w=%d it=%d cpid=%ld | read('K') nr=%zd ch=%d errno=%d (%s)\n",
                   w, it, (long)cpid, nr, (int)ch, errno, strerror(errno));
            fflush(stdout);
            (void)kill(cpid, SIGKILL);
            while (waitpid(cpid, NULL, 0) < 0 && errno == EINTR) {}
            close(c2p[0]);
            close(wfd);
            return 1;
        }

        if (kill(cpid, SIGKILL) != 0) {
            printf("FAIL | w=%d it=%d cpid=%ld | kill(SIGKILL) errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            close(c2p[0]);
            close(wfd);
            return 1;
        }

        if (watchdog_pipe_eof(c2p[0], w, it, cpid) != 0) {
            close(c2p[0]);
            close(wfd);
            return 1;
        }
        close(c2p[0]);

        if (watchdog_waitpid(cpid, w, it) != 0) {
            close(wfd);
            return 1;
        }

        if (set_lock(wfd, F_SETLK, F_UNLCK, offset, REGION_SIZE) != 0) {
            printf("FAIL | w=%d it=%d cpid=%ld | F_UNLCK errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            close(wfd);
            return 1;
        }

        struct flock chk;
        memset(&chk, 0, sizeof(chk));
        chk.l_type = F_WRLCK;
        chk.l_whence = SEEK_SET;
        chk.l_start = offset;
        chk.l_len = REGION_SIZE;
        if (fcntl(wfd, F_GETLK, &chk) != 0) {
            printf("FAIL | w=%d it=%d cpid=%ld | F_GETLK errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            close(wfd);
            return 1;
        }
        if (chk.l_type != F_UNLCK) {
            printf("FAIL | w=%d it=%d cpid=%ld | leaked lock type=%d pid=%ld\n",
                   w, it, (long)cpid, (int)chk.l_type, (long)chk.l_pid);
            fflush(stdout);
            close(wfd);
            return 1;
        }

        if (set_lock(wfd, F_SETLK, F_WRLCK, offset, REGION_SIZE) != 0) {
            printf("FAIL | w=%d it=%d cpid=%ld | re-lock F_WRLCK errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            close(wfd);
            return 1;
        }
    }

    (void)set_lock(wfd, F_SETLK, F_UNLCK, offset, REGION_SIZE);
    close(wfd);
    return 0;
}

int main(void)
{
    TEST_START("bugfix-sigkill-fcntl-race");

    (void)mkdir("/var", 0755);
    (void)mkdir("/var/tmp", 01777);
    int fd = open(LOCK_PATH, O_CREAT | O_RDWR | O_TRUNC, 0644);
    CHECK(fd >= 0, "create lock backing file");
    if (fd >= 0) {
        CHECK(ftruncate(fd, (off_t)NUM_WORKERS * REGION_SIZE) == 0,
              "resize lock backing file");
        close(fd);
    }

    pid_t workers[NUM_WORKERS];
    for (int w = 0; w < NUM_WORKERS; w++) {
        fflush(stdout);
        pid_t pid = fork();
        CHECK(pid >= 0, "fork worker");
        if (pid < 0) {
            for (int j = 0; j < w; j++) {
                (void)kill(workers[j], SIGKILL);
                (void)waitpid(workers[j], NULL, 0);
            }
            (void)unlink(LOCK_PATH);
            TEST_DONE();
        }
        if (pid == 0) {
            _exit(run_worker(w));
        }
        workers[w] = pid;
    }

    for (int w = 0; w < NUM_WORKERS; w++) {
        int st = 0;
        pid_t wr;
        do {
            wr = waitpid(workers[w], &st, 0);
        } while (wr < 0 && errno == EINTR);
        CHECK(wr == workers[w], "waitpid worker");
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "worker completed all rounds");
    }

    (void)unlink(LOCK_PATH);
    TEST_DONE();
}
