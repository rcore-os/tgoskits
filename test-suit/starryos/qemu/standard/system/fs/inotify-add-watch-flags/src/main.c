#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <unistd.h>

static int read_events_mask(int ifd, int expected_wd)
{
    char buf[512];
    int combined = 0;
    ssize_t n = read(ifd, buf, sizeof(buf));
    if (n <= 0)
        return 0;
    for (ssize_t off = 0; off < n;) {
        struct inotify_event *ev = (struct inotify_event *)(buf + off);
        if (ev->wd == expected_wd)
            combined |= (int)ev->mask;
        off += (ssize_t)(sizeof(struct inotify_event) + ev->len);
    }
    return combined;
}

int main(void)
{
    TEST_START("inotify_add_watch flags semantics");

    char base[2048];
    char file_path[4096];
    char dir_path[4096];
    char link_path[4096];
    char child_path[4096];

    CHECK_RET(test_workspace_path(base, sizeof(base), "inotify-flags"), 0,
              "resolve workspace path");
    CHECK_RET(mkdir(base, 0755), 0, "create base directory");

    snprintf(file_path, sizeof(file_path), "%s/regfile", base);
    snprintf(dir_path, sizeof(dir_path), "%s/subdir", base);
    snprintf(link_path, sizeof(link_path), "%s/dirlink", base);
    snprintf(child_path, sizeof(child_path), "%s/subdir/probe", base);

    int fd = open(file_path, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(fd >= 0, "create regular file");
    if (fd >= 0)
        CHECK_CLEANUP(close(fd) == 0, "close regular file");

    CHECK_RET(mkdir(dir_path, 0755), 0, "create subdirectory");
    CHECK_RET(symlink(dir_path, link_path), 0, "create symlink to subdirectory");

    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    CHECK(ifd >= 0, "inotify_init1 succeeds");
    if (ifd < 0)
        goto cleanup;

    /* 1. Flag-only mask without event bits must fail with EINVAL. */
    CHECK_ERR(inotify_add_watch(ifd, dir_path, 0), EINVAL,
              "inotify_add_watch rejects mask with no event bits");

    /* 2. IN_ONLYDIR on a regular file must fail with ENOTDIR. */
    CHECK_ERR(inotify_add_watch(ifd, file_path, IN_MODIFY | IN_ONLYDIR), ENOTDIR,
              "IN_ONLYDIR rejects regular file with ENOTDIR");

    /* 3. IN_ONLYDIR + IN_DONT_FOLLOW on symlink to dir must fail with ENOTDIR. */
    CHECK_ERR(inotify_add_watch(ifd, link_path, IN_MODIFY | IN_ONLYDIR | IN_DONT_FOLLOW),
              ENOTDIR, "IN_DONT_FOLLOW + IN_ONLYDIR rejects symlink with ENOTDIR");

    /* 4. IN_ONLYDIR on directory succeeds. */
    int wd_dir = inotify_add_watch(ifd, dir_path, IN_CREATE | IN_ONLYDIR);
    CHECK(wd_dir >= 0, "IN_ONLYDIR succeeds on directory");

    /* 5. IN_MASK_CREATE rejects existing watch with EEXIST. */
    CHECK_ERR(inotify_add_watch(ifd, dir_path, IN_DELETE | IN_MASK_CREATE), EEXIST,
              "IN_MASK_CREATE fails with EEXIST on existing watch");

    /* 6. IN_MASK_ADD | IN_MASK_CREATE together is invalid (EINVAL). */
    CHECK_ERR(inotify_add_watch(ifd, dir_path, IN_DELETE | IN_MASK_ADD | IN_MASK_CREATE),
              EINVAL, "IN_MASK_ADD | IN_MASK_CREATE fails with EINVAL");

    /* 7. IN_MASK_ADD merges new bits without dropping IN_CREATE. */
    int wd_merged = inotify_add_watch(ifd, dir_path, IN_DELETE | IN_MASK_ADD);
    CHECK(wd_merged == wd_dir, "IN_MASK_ADD returns existing watch descriptor");

    int cfd = open(child_path, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(cfd >= 0, "create child file in watched directory");
    if (cfd >= 0)
        CHECK_CLEANUP(close(cfd) == 0, "close child file");
    CHECK_RET(unlink(child_path), 0, "unlink child file in watched directory");

    int seen = read_events_mask(ifd, wd_dir);
    CHECK((seen & IN_CREATE) != 0, "IN_MASK_ADD preserves previous IN_CREATE bit");
    CHECK((seen & IN_DELETE) != 0, "IN_MASK_ADD adds new IN_DELETE bit");

    CHECK_CLEANUP(inotify_rm_watch(ifd, wd_dir) == 0, "remove watch");
    CHECK_CLEANUP(close(ifd) == 0, "close inotify fd");

cleanup:
    unlink(link_path);
    unlink(file_path);
    rmdir(dir_path);
    rmdir(base);
    TEST_DONE();
}
