#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int switch_user(uid_t uid, gid_t gid) {
    if (setresgid(gid, gid, (gid_t)0) != 0) {
        fprintf(stderr, "setresgid(%u) failed: %s\n", gid, strerror(errno));
        return -1;
    }
    if (setresuid(uid, uid, (uid_t)0) != 0) {
        fprintf(stderr, "setresuid(%u) failed: %s\n", uid, strerror(errno));
        return -1;
    }
    return 0;
}

static int check_owner(const char *path, uid_t expected_uid, gid_t expected_gid) {
    struct stat st;
    if (stat(path, &st) != 0) {
        fprintf(stderr, "stat(%s) failed: %s\n", path, strerror(errno));
        return -1;
    }
    if (st.st_uid != expected_uid) {
        fprintf(stderr, "%s: expected uid=%u got uid=%u\n",
                path, expected_uid, st.st_uid);
        return -1;
    }
    if (st.st_gid != expected_gid) {
        fprintf(stderr, "%s: expected gid=%u got gid=%u\n",
                path, expected_gid, st.st_gid);
        return -1;
    }
    return 0;
}

static int check_owner_fd(int fd, uid_t expected_uid, gid_t expected_gid) {
    struct stat st;
    if (fstat(fd, &st) != 0) {
        fprintf(stderr, "fstat(fd=%d) failed: %s\n", fd, strerror(errno));
        return -1;
    }
    if (st.st_uid != expected_uid) {
        fprintf(stderr, "fd=%d: expected uid=%u got uid=%u\n",
                fd, expected_uid, st.st_uid);
        return -1;
    }
    if (st.st_gid != expected_gid) {
        fprintf(stderr, "fd=%d: expected gid=%u got gid=%u\n",
                fd, expected_gid, st.st_gid);
        return -1;
    }
    return 0;
}

static int shared_tmpfs_file(const char *directory) {
    char path[128];
    snprintf(path, sizeof(path), "%s/starry-shared-%ld", directory, (long)getpid());
    int fd = syscall(SYS_openat, AT_FDCWD, path,
                     O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    if (fd < 0) {
        fprintf(stderr, "shared tmpfs create %s: %s\n", path, strerror(errno));
        return 1;
    }
    const char value[] = "shared tmpfs";
    char contents[sizeof(value)];
    struct stat metadata = {0};
    int failed = syscall(SYS_write, fd, value, sizeof(value)) != (ssize_t)sizeof(value)
        || syscall(SYS_lseek, fd, 0, SEEK_SET) != 0
        || syscall(SYS_read, fd, contents, sizeof(contents)) != (ssize_t)sizeof(contents)
        || memcmp(contents, value, sizeof(value)) != 0
        || fstat(fd, &metadata) != 0
        || metadata.st_uid != 1000 || metadata.st_gid != 1000;
    if (failed)
        fprintf(stderr, "shared tmpfs file contents/owner %s: %s\n", path, strerror(errno));
    int closed = syscall(SYS_close, fd);
    int removed = syscall(SYS_unlinkat, AT_FDCWD, path, 0);
    if (closed != 0 || removed != 0)
        failed = 1;
    return failed;
}

static void check_bootstrap_shared_tmpfs(void) {
    const char *directories[] = {"/dev/shm", "/tmp"};
    for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); ++i) {
        struct stat metadata = {0};
        int result = stat(directories[i], &metadata);
        CHECK_RET(result, 0, "stat bootstrap shared tmpfs root");
        if (result == 0) {
            CHECK(metadata.st_uid == 0 && metadata.st_gid == 0 &&
                  (metadata.st_mode & 07777) == 01777,
                  "bootstrap shared tmpfs root is 0:0 mode 01777");
        }
    }

    pid_t child = fork();
    CHECK(child >= 0, "fork an ordinary shared-memory file user");
    if (child == 0) {
        if (syscall(SYS_setresgid, 1000, 1000, 1000) != 0 ||
            syscall(SYS_setresuid, 1000, 1000, 1000) != 0)
            _exit(2);
        for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); ++i)
            if (shared_tmpfs_file(directories[i]) != 0)
                _exit(3 + (int)i);
        _exit(0);
    }
    if (child > 0) {
        int status = 0;
        pid_t waited = waitpid(child, &status, 0);
        CHECK_RET(waited, child, "wait for ordinary shared-memory file user");
        if (waited == child) {
            if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
                fprintf(stderr, "shared tmpfs child status=%d\n", status);
            CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
                  "bootstrap shared tmpfs permits uid 1000 file creation and I/O");
        }
    }
}

int main(void) {
    TEST_START("vfs-ownership");
    check_bootstrap_shared_tmpfs();

    char path_buf[256];
    int fd;
    uid_t test_uid = 70;
    gid_t test_gid = 70;

    /* ── Root-created files on tmpfs ─────────────────────── */
    const char *tmp_dir = "/tmp/vfs-owner-test-XXXXXX";
    char *dir_template = strdup(tmp_dir);
    if (!mkdtemp(dir_template)) {
        perror("mkdtemp");
        return 1;
    }
    CHECK_RET(chmod(dir_template, 0777), 0,
              "make tmpfs ownership test directory writable");

    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    FILE *f = fopen(path_buf, "w");
    CHECK(f != NULL, "create file as root (tmpfs)");
    if (f) fclose(f);
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root file uid/gid (tmpfs)");

    snprintf(path_buf, sizeof(path_buf), "%s/root_dir", dir_template);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as root (tmpfs)");
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root dir uid/gid (tmpfs)");

    /* ── Root-created files on ext4 rootfs ───────────────── */
    const char *root_test_dir = "/vfs-owner-ext4-test";
    rmdir(root_test_dir);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    unlink(path_buf);

    CHECK_RET(mkdir(root_test_dir, 0777), 0, "create ext4 test dir");
    CHECK_RET(chmod(root_test_dir, 0777), 0,
              "make ext4 ownership test directory writable");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file as root (ext4)");
    if (fd >= 0) close(fd);
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root file uid/gid (ext4)");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as root (ext4)");
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root dir uid/gid (ext4)");

    /* ── Non-root (uid=70, gid=70) created files ────────── */
    CHECK_RET(switch_user(test_uid, test_gid), 0, "switch to uid=70");
    CHECK(geteuid() == test_uid, "effective uid is 70");
    CHECK(getegid() == test_gid, "effective gid is 70");

    /* tmpfs */
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    f = fopen(path_buf, "w");
    CHECK(f != NULL, "create file as uid 70 (tmpfs)");
    if (f) fclose(f);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 file owner (tmpfs)");

    snprintf(path_buf, sizeof(path_buf), "%s/postgres_dir", dir_template);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as uid 70 (tmpfs)");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 dir owner (tmpfs)");

    /* ext4 rootfs */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file as uid 70 (ext4)");
    if (fd >= 0) close(fd);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 file owner (ext4)");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_dir", root_test_dir);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as uid 70 (ext4)");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 dir owner (ext4)");

    /* ── Ownership persists after switch back to root ───── */
    switch_user(0, 0);
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "persist: uid 70 tmpfs file still owned by 70");
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "persist: uid 70 ext4 file still owned by 70");

    /* ── chown by root ──────────────────────────────────── */
    /* ext4 file */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    CHECK_RET(chown(path_buf, 100, 200), 0, "root chown ext4 file to 100:200");
    CHECK_RET(check_owner(path_buf, 100, 200), 0,
              "ext4 file ownership changed to 100:200");

    /* ext4 dir */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    CHECK_RET(chown(path_buf, 100, 200), 0, "root chown ext4 dir to 100:200");
    CHECK_RET(check_owner(path_buf, 100, 200), 0,
              "ext4 dir ownership changed to 100:200");

    /* tmpfs file */
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    CHECK_RET(chown(path_buf, 50, 60), 0, "root chown tmpfs file to 50:60");
    CHECK_RET(check_owner(path_buf, 50, 60), 0,
              "tmpfs file ownership changed to 50:60");

    /* chown back to root */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    CHECK_RET(chown(path_buf, 0, 0), 0, "root chown ext4 file back to 0:0");
    CHECK_RET(check_owner(path_buf, 0, 0), 0,
              "ext4 file ownership restored to 0:0");

    /* ── fchown by root ─────────────────────────────────── */
    snprintf(path_buf, sizeof(path_buf), "%s/fchown_test", dir_template);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file for fchown test");
    CHECK_RET(fchown(fd, 77, 88), 0, "root fchown to 77:88");
    CHECK_RET(check_owner_fd(fd, 77, 88), 0, "fstat confirms fchown 77:88");
    close(fd);

    /* ── Non-root cannot chown another user's file ──────── */
    switch_user(test_uid, test_gid);
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    CHECK_ERR(chown(path_buf, 42, 42), EPERM,
              "uid 70 chown root-owned file → EPERM");
    CHECK_RET(check_owner(path_buf, 50, 60), 0,
              "root-owned file unchanged after denied chown");

    /* Non-root cannot give away own file */
    snprintf(path_buf, sizeof(path_buf), "%s/chown_self", dir_template);
    f = fopen(path_buf, "w");
    CHECK(f != NULL, "create self-owned file as uid 70");
    if (f) fclose(f);
    CHECK_ERR(chown(path_buf, 999, 999), EPERM,
              "uid 70 cannot give away file to uid 999");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "self-owned file unchanged after denied chown");

    /* ── Cleanup ────────────────────────────────────────── */
    switch_user(0, 0);
    /* tmpfs */
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/chown_self", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/fchown_test", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_dir", dir_template);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/root_dir", dir_template);
    rmdir(path_buf);
    rmdir(dir_template);
    free(dir_template);
    /* ext4 */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_dir", root_test_dir);
    rmdir(path_buf);
    rmdir(root_test_dir);

    TEST_DONE();
    return 0;
}
