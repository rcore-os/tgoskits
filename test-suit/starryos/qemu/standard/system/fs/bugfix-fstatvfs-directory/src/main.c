#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <unistd.h>

#ifndef SYS_memfd_secret
/* Linux LoongArch headers omit this number; StarryOS dispatches slot 447. */
#define SYS_memfd_secret 447
#endif

/* Linux include/linux/statfs.h; not exposed by libc's statvfs headers. */
#define STATFS_VALID 0x20

static int passed;
static int failed;

static void expect_true(int condition, const char *name)
{
    if (condition) {
        printf("PASS: %s\n", name);
        passed++;
        return;
    }
    printf("FAIL: %s: errno=%d (%s)\n", name, errno, strerror(errno));
    failed++;
}

/* The path and descriptor must observe one published root geometry, including
 * when boot preparation has expanded the underlying ext4 filesystem. */
static void verify_root_filesystem_statistics(void)
{
    struct statfs by_path, by_fd;
    int root_fd = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    expect_true(root_fd >= 0, "open root directory fd");
    if (root_fd < 0) {
        return;
    }
    int path_result = syscall(SYS_statfs, "/", &by_path);
    expect_true(path_result == 0, "statfs reports root filesystem");
    int fd_result = syscall(SYS_fstatfs, root_fd, &by_fd);
    expect_true(fd_result == 0, "fstatfs reports root filesystem");
    close(root_fd);
    if (path_result != 0 || fd_result != 0) {
        return;
    }
    expect_true(by_path.f_flags & STATFS_VALID, "root statfs sets ST_VALID");
    expect_true(by_fd.f_flags & STATFS_VALID, "root fstatfs sets ST_VALID");
    expect_true(by_path.f_type == by_fd.f_type
                && by_path.f_bsize == by_fd.f_bsize
                && by_path.f_blocks == by_fd.f_blocks,
                "root path and fd report the same geometry");
    /* Free counters are independent snapshots; another process may allocate
     * between these calls without changing the published filesystem geometry. */
    expect_true(by_path.f_bsize > 0 && by_path.f_blocks > 0
                && by_path.f_bfree <= by_path.f_blocks
                && by_path.f_bavail <= by_path.f_bfree,
                "root filesystem capacity is consistent");
    expect_true(by_fd.f_bsize > 0 && by_fd.f_blocks > 0
                && by_fd.f_bfree <= by_fd.f_blocks
                && by_fd.f_bavail <= by_fd.f_bfree,
                "root fd capacity is consistent");
    if (by_path.f_bsize <= 0 || by_path.f_blocks > UINT64_MAX / by_path.f_bsize) {
        expect_true(0, "root filesystem byte size is representable");
        return;
    }
    const uint64_t capacity = (uint64_t)by_path.f_blocks * by_path.f_bsize;
    printf("STARRY_ROOT_STATFS_BYTES=%llu\n", (unsigned long long)capacity);
    const char *expected = getenv("STARRY_ROOT_EXPECTED_BYTES");
    if (expected != NULL) {
        char *end;
        errno = 0;
        unsigned long long target = strtoull(expected, &end, 10);
        expect_true(errno == 0 && *expected != '\0' && *end == '\0'
                    && target > 0 && capacity == target,
                    "boot growth publishes the enlarged root capacity");
    }
}

static int same_fsid(fsid_t left, fsid_t right)
{
    return left.__val[0] == right.__val[0] && left.__val[1] == right.__val[1];
}

static fsid_t verify_and_close_filesystem(int fd, unsigned long magic, const char *name)
{
    struct statfs filesystem = {0};
    if (fd < 0) {
        printf("Could not open descriptor for %s\n", name);
        expect_true(0, name);
        return filesystem.f_fsid;
    }

    errno = 0;
    long result = syscall(SYS_fstatfs, fd, &filesystem);
    int matches = result == 0 && (unsigned long)filesystem.f_type == magic &&
                  (filesystem.f_flags & STATFS_VALID) &&
                  (filesystem.f_fsid.__val[0] || filesystem.f_fsid.__val[1]);
    if (result == 0 && !matches) {
        printf("%s: f_type=%#lx (expected %#lx), f_flags=%#lx (expected ST_VALID), "
               "f_fsid={%#x, %#x} (expected nonzero)\n",
               name, (unsigned long)filesystem.f_type, magic,
               (unsigned long)filesystem.f_flags,
               (unsigned int)filesystem.f_fsid.__val[0],
               (unsigned int)filesystem.f_fsid.__val[1]);
    }
    expect_true(matches, name);
    close(fd);
    return filesystem.f_fsid;
}

static void expect_fd_syscall_unavailable(long number, const char *name)
{
    errno = 0;
    long fd = syscall(number, O_CLOEXEC);
    expect_true(fd == -1 && errno == ENOSYS, name);
    if (fd >= 0) {
        close(fd);
    }
}

static void verify_descriptor_filesystems(void)
{
    fsid_t pipe_fsid = {0}, socket_fsid = {0};
    int pair[2];
    if (pipe2(pair, O_CLOEXEC) == 0) {
        pipe_fsid = verify_and_close_filesystem(pair[0], 0x50495045, "fstatfs reports pipefs");
        close(pair[1]);
        errno = 0;
        expect_true(syscall(SYS_fstatfs, pair[0], NULL) == -1 && errno == EBADF,
                    "fstatfs rejects a closed fd before checking the output pointer");
    } else {
        expect_true(0, "create anonymous pipe");
    }

    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) == 0) {
        socket_fsid = verify_and_close_filesystem(pair[0], 0x534f434b, "fstatfs reports sockfs");
        errno = 0;
        expect_true(syscall(SYS_fstatfs, pair[1], NULL) == -1 && errno == EFAULT,
                    "fstatfs rejects an invalid output pointer for a valid fd");
        close(pair[1]);
    } else {
        expect_true(0, "create socketpair");
    }

    fsid_t event_fsid = verify_and_close_filesystem(eventfd(0, EFD_CLOEXEC), 0x09041934,
                                                   "fstatfs reports anon_inodefs for eventfd");
    fsid_t epoll_fsid = verify_and_close_filesystem(epoll_create1(EPOLL_CLOEXEC), 0x09041934,
                                                   "fstatfs reports anon_inodefs for epoll");
    expect_true(same_fsid(event_fsid, epoll_fsid), "eventfd and epoll share an anon_inodefs fsid");
    expect_true(!same_fsid(pipe_fsid, socket_fsid) && !same_fsid(pipe_fsid, event_fsid) &&
                !same_fsid(socket_fsid, event_fsid), "pipefs, sockfs and anon_inodefs have distinct fsids");
    verify_and_close_filesystem(syscall(SYS_memfd_create, "statfs", 0), 0x01021994,
                                "fstatfs reports the memfd's tmpfs");
    verify_and_close_filesystem(open("/proc/self/mountinfo", O_RDONLY | O_CLOEXEC),
                                0x9fa0, "fstatfs reports procfs for mountinfo");
    verify_and_close_filesystem(open("/proc/self/ns/mnt", O_RDONLY | O_CLOEXEC),
                                0x6e736673, "fstatfs reports nsfs for a namespace fd");
    verify_and_close_filesystem(syscall(SYS_pidfd_open, getpid(), 0), 0x50494446,
                                "fstatfs reports pidfs for a pidfd");

    const char *queue_name = "starry-statfs-fsid";
    int queue = syscall(SYS_mq_open, queue_name, O_CREAT | O_EXCL | O_RDWR, 0600, NULL);
    if (queue >= 0) {
        expect_true(syscall(SYS_mq_unlink, queue_name) == 0, "unlink the test message queue");
    }
    fsid_t queue_fsid = verify_and_close_filesystem(queue, 0x19800202, "fstatfs reports mqueuefs");
    struct statfs mqueue_fs;
    expect_true(syscall(SYS_statfs, "/dev/mqueue", &mqueue_fs) == 0 &&
                same_fsid(queue_fsid, mqueue_fs.f_fsid), "queue fd and mqueue mount share an fsid");

    /* Unsupported creation calls must not hand out fds without a backing filesystem. */
    expect_fd_syscall_unavailable(SYS_userfaultfd, "userfaultfd returns ENOSYS without an fd");
    expect_fd_syscall_unavailable(SYS_memfd_secret, "memfd_secret returns ENOSYS without an fd");
}

static void verify_readonly_mount_flags(const char *path)
{
    errno = 0;
    if (mount("tmpfs", path, "tmpfs", MS_RDONLY | MS_NOSUID, NULL) != 0) {
        expect_true(0, "mount read-only tmpfs with nosuid");
        return;
    }

    struct statfs filesystem;
    const unsigned long required = STATFS_VALID | ST_RDONLY | ST_NOSUID;
    long result = syscall(SYS_statfs, path, &filesystem);
    expect_true(result == 0 && ((unsigned long)filesystem.f_flags & required) == required,
                "statfs reports ST_VALID alongside ST_RDONLY and ST_NOSUID");
    expect_true(umount(path) == 0, "unmount read-only tmpfs");
}

int main(void)
{
    const char *directory_path = "/tmp/bugfix-fstatvfs-directory";
    const char *file_path = "/tmp/bugfix-fstatvfs-directory/file";
    struct statvfs filesystem;

    printf("=== bugfix-fstatvfs-directory ===\n");
    verify_root_filesystem_statistics();
    verify_descriptor_filesystems();
    mkdir(directory_path, 0700);

    int directory_fd = open(directory_path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    expect_true(directory_fd >= 0, "open directory fd");
    if (directory_fd >= 0) {
        errno = 0;
        int result = fstatvfs(directory_fd, &filesystem);
        expect_true(result == 0, "fstatvfs accepts directory fd");
        if (result == 0) {
            expect_true(filesystem.f_bsize > 0,
                        "directory fstatvfs reports block size");
        }
        close(directory_fd);
    }

    int file_fd = open(file_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0600);
    expect_true(file_fd >= 0, "open regular file fd");
    if (file_fd >= 0) {
        errno = 0;
        expect_true(fstatvfs(file_fd, &filesystem) == 0,
                    "fstatvfs accepts regular file fd");
        close(file_fd);
    }

    errno = 0;
    expect_true(fstatvfs(-1, &filesystem) == -1 && errno == EBADF,
                "fstatvfs rejects invalid fd with EBADF");

    unlink(file_path);
    verify_readonly_mount_flags(directory_path);
    rmdir(directory_path);

    printf("=== Results: %d passed, %d failed ===\n", passed, failed);
    if (failed == 0) {
        puts("STARRY_FSTATVFS_DIRECTORY_PASSED");
        puts("STARRY_GROUPED_TEST_PASSED: bugfix-fstatvfs-directory");
        return EXIT_SUCCESS;
    }
    puts("STARRY_GROUPED_TEST_FAILED: bugfix-fstatvfs-directory");
    return EXIT_FAILURE;
}
