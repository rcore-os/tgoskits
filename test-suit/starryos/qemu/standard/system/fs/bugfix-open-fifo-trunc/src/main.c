/*
 * bugfix-open-fifo-trunc: POSIX open(2) / Linux fs/open.c ignore O_TRUNC on
 * FIFOs (and only truncate regular files). Opening a FIFO on ext4 with
 * O_WRONLY|O_CREAT|O_TRUNC (as POSIX shell `>` redirection does),
 * O_WRONLY|O_TRUNC, O_RDWR|O_TRUNC, or O_RDONLY|O_TRUNC|O_NONBLOCK must
 * succeed rather than failing with EINVAL; O_WRONLY|O_TRUNC|O_NONBLOCK with
 * zero readers must fail with ENXIO (not EINVAL); and regular files opened
 * with O_WRONLY|O_TRUNC or O_RDONLY|O_TRUNC must still truncate to 0 bytes.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/vfs.h>
#include <unistd.h>

#define STARRY_TMPFS_MAGIC 0x01021994UL

static int failures;

static void fail(const char *dir, const char *msg)
{
    fprintf(stderr, "FAIL [%s]: %s (errno=%d: %s)\n", dir, msg, errno,
            strerror(errno));
    failures++;
}

static int write_full(int fd, const char *data, size_t len)
{
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, data + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR)
            continue;
        return -1;
    }
    return 0;
}

static int read_full(int fd, char *buf, size_t len)
{
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR)
            continue;
        return -1;
    }
    return 0;
}

static void verify_fifo_roundtrip(const char *dir, const char *fifo_path,
                                  int writer_flags, mode_t mode,
                                  const char *label)
{
    const char *payload = "fifo-o-trunc-payload-0123456789";
    size_t len = strlen(payload);
    char buf[64] = {0};

    /* Single-threaded, deadlock-free: open non-blocking reader first. */
    errno = 0;
    int rfd = open(fifo_path, O_RDONLY | O_NONBLOCK);
    if (rfd < 0) {
        fail(dir, "open(fifo, O_RDONLY|O_NONBLOCK) setup");
        return;
    }

    errno = 0;
    int wfd = (writer_flags & O_CREAT)
                  ? open(fifo_path, writer_flags, mode)
                  : open(fifo_path, writer_flags);
    if (wfd < 0) {
        fail(dir, label);
        close(rfd);
        return;
    }

    if (write_full(wfd, payload, len) != 0) {
        fail(dir, label);
        close(wfd);
        close(rfd);
        return;
    }
    if (read_full(rfd, buf, len) != 0 || memcmp(buf, payload, len) != 0) {
        fail(dir, label);
    }

    close(wfd);
    close(rfd);
}

static void verify_regular_trunc(const char *dir, const char *reg_path,
                                 int trunc_flags, const char *label)
{
    unlink(reg_path);
    int fd = open(reg_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        fail(dir, "setup regular file");
        return;
    }
    const char *initial = "regular-file-initial-content";
    if (write_full(fd, initial, strlen(initial)) != 0) {
        fail(dir, "write regular file");
        close(fd);
        unlink(reg_path);
        return;
    }
    close(fd);

    errno = 0;
    int tfd = open(reg_path, trunc_flags);
    if (tfd < 0) {
        fail(dir, label);
        unlink(reg_path);
        return;
    }
    close(tfd);

    struct stat st;
    if (stat(reg_path, &st) != 0) {
        fail(dir, "stat regular file after O_TRUNC");
    } else if (st.st_size != 0) {
        fprintf(stderr, "FAIL [%s]: %s left size=%ld (expected 0)\n",
                dir, label, (long)st.st_size);
        failures++;
    }
    unlink(reg_path);
}

static void run_suite_in_dir(const char *base_dir, int must_not_be_tmpfs)
{
    if (mkdir(base_dir, 0755) != 0 && errno != EEXIST) {
        fail(base_dir, "mkdir base_dir");
        return;
    }

    struct statfs sfs;
    if (statfs(base_dir, &sfs) != 0) {
        fail(base_dir, "statfs base_dir");
        return;
    }
    printf("bugfix-open-fifo-trunc: %s statfs f_type=0x%lx\n",
           base_dir, (unsigned long)sfs.f_type);
    if (must_not_be_tmpfs && (unsigned long)sfs.f_type == STARRY_TMPFS_MAGIC) {
        fprintf(stderr,
                "FAIL [%s]: expected persistent filesystem, got tmpfs (0x%lx)\n",
                base_dir, (unsigned long)sfs.f_type);
        failures++;
        return;
    }

    char fifo_path[256];
    char reg_path[256];
    pid_t pid = getpid();
    snprintf(fifo_path, sizeof(fifo_path), "%s/bugfix_open_fifo_trunc_%ld.fifo",
             base_dir, (long)pid);
    snprintf(reg_path, sizeof(reg_path), "%s/bugfix_open_fifo_trunc_%ld.reg",
             base_dir, (long)pid);

    unlink(fifo_path);
    unlink(reg_path);

    if (mkfifo(fifo_path, 0666) != 0) {
        fail(base_dir, "mkfifo");
        return;
    }

    /* 1. O_WRONLY|O_CREAT|O_TRUNC (shell `>` redirection) */
    verify_fifo_roundtrip(base_dir, fifo_path, O_WRONLY | O_CREAT | O_TRUNC,
                          0666, "open(fifo, O_WRONLY|O_CREAT|O_TRUNC)");

    /* 2. O_WRONLY|O_TRUNC (without O_CREAT) */
    verify_fifo_roundtrip(base_dir, fifo_path, O_WRONLY | O_TRUNC, 0,
                          "open(fifo, O_WRONLY|O_TRUNC)");

    /* 3. O_RDWR|O_TRUNC (self round-trip) */
    {
        const char *msg = "rdwr-o-trunc-payload";
        size_t len = strlen(msg);
        char buf[32] = {0};
        errno = 0;
        int rwfd = open(fifo_path, O_RDWR | O_TRUNC);
        if (rwfd < 0) {
            fail(base_dir, "open(fifo, O_RDWR|O_TRUNC)");
        } else {
            if (write_full(rwfd, msg, len) != 0
                || read_full(rwfd, buf, len) != 0
                || memcmp(buf, msg, len) != 0) {
                fail(base_dir, "roundtrip(fifo, O_RDWR|O_TRUNC)");
            }
            close(rwfd);
        }
    }

    /* 4. O_RDONLY|O_TRUNC|O_NONBLOCK must succeed (not EINVAL) */
    errno = 0;
    int rfd = open(fifo_path, O_RDONLY | O_TRUNC | O_NONBLOCK);
    if (rfd < 0) {
        fail(base_dir, "open(fifo, O_RDONLY|O_TRUNC|O_NONBLOCK)");
    } else {
        close(rfd);
    }

    /* 5. O_WRONLY|O_TRUNC|O_NONBLOCK with zero readers must return ENXIO, not EINVAL */
    errno = 0;
    int no_reader = open(fifo_path, O_WRONLY | O_TRUNC | O_NONBLOCK);
    if (no_reader >= 0) {
        close(no_reader);
        fail(base_dir, "open(fifo, O_WRONLY|O_TRUNC|O_NONBLOCK) with 0 readers unexpectedly succeeded");
    } else if (errno != ENXIO) {
        fail(base_dir, "open(fifo, O_WRONLY|O_TRUNC|O_NONBLOCK) with 0 readers expected ENXIO");
    }

    unlink(fifo_path);

    /* 6. Regular files opened with O_WRONLY|O_TRUNC or O_RDONLY|O_TRUNC still truncate to 0 */
    verify_regular_trunc(base_dir, reg_path, O_WRONLY | O_TRUNC,
                         "open(regular, O_WRONLY|O_TRUNC)");
    verify_regular_trunc(base_dir, reg_path, O_RDONLY | O_TRUNC,
                         "open(regular, O_RDONLY|O_TRUNC)");
}

int main(void)
{
    run_suite_in_dir("/tmp", 0);
    run_suite_in_dir("/var/tmp", 1);

    if (failures != 0) {
        fprintf(stderr, "bugfix-open-fifo-trunc: %d failure(s)\n", failures);
        return 1;
    }
    puts("bugfix-open-fifo-trunc: PASS");
    return 0;
}
