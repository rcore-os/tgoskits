/*
 * Direct fchmod rejects O_PATH; path lookup through its procfs link and
 * fchmodat2(AT_EMPTY_PATH) resolve the inode independently of that restriction.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_fchmodat2
#define SYS_fchmodat2 452
#endif

int main(void)
{
    const char *file = "/tmp/bug_path_fchmod_bypass";
    unlink(file);
    int fd0 = open(file, O_CREAT | O_WRONLY, 0644);
    if (fd0 < 0) { perror("setup"); return 1; }
    close(fd0);

    int fd = open(file, O_PATH);
    if (fd < 0) {
        printf("FAIL: open(file, O_PATH) -> -1 errno=%d (%s)\n", errno, strerror(errno));
        unlink(file);
        return 1;
    }

    errno = 0;
    int rc = syscall(SYS_fchmod, fd, 0600);
    int ok;
    struct stat st = {0};
    if (rc == -1 && errno == EBADF && fstat(fd, &st) == 0 &&
        (st.st_mode & 0777) == 0644) {
        printf("PASS: fchmod(O_PATH fd) -> -1 EBADF\n");
        ok = 1;
    } else {
        fstat(fd, &st);
        printf("FAIL: fchmod returned %d errno=%d (%s); file mode now %04o\n",
               rc, errno, strerror(errno), (unsigned)(st.st_mode & 07777));
        ok = 0;
    }

    if (syscall(SYS_fchmodat2, fd, "", 0600, AT_EMPTY_PATH) != 0 ||
        fstat(fd, &st) != 0 || (st.st_mode & 0777) != 0600) {
        printf("FAIL: fchmodat2 with O_PATH and AT_EMPTY_PATH did not update the mode\n");
        ok = 0;
    }

    char procpath[64];
    snprintf(procpath, sizeof(procpath), "/proc/self/fd/%d", fd);
    if (syscall(SYS_fchmodat2, AT_FDCWD, procpath, 0640, 0) != 0 ||
        fstat(fd, &st) != 0 || (st.st_mode & 0777) != 0640) {
        printf("FAIL: fchmodat2 procfs lookup did not update the mode\n");
        ok = 0;
    }

    errno = 0;
    if (syscall(SYS_fchmodat2, fd, NULL, 0660, AT_EMPTY_PATH) != -1 ||
        errno != EFAULT || fstat(fd, &st) != 0 ||
        (st.st_mode & 0777) != 0640) {
        printf("FAIL: NULL fchmodat2 pathname must return EFAULT without changing mode\n");
        ok = 0;
    }

    close(fd);
    unlink(file);
    return ok ? 0 : 1;
}
