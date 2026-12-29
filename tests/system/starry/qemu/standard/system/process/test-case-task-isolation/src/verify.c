#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/file.h>
#include <unistd.h>

#define LOCK_PATH "/tmp/starry-case-task-isolation.lock"

int main(void)
{
    int fd = open(LOCK_PATH, O_RDWR);
    if (fd < 0) {
        perror("open case-isolation lock");
        return 1;
    }
    if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
        int saved_errno = errno;
        close(fd);
        (void)unlink(LOCK_PATH);
        if (saved_errno == EWOULDBLOCK) {
            fprintf(stderr,
                    "CASE_TASK_ISOLATION_FAILED: descendant from previous case still owns lock\n");
        } else {
            errno = saved_errno;
            perror("acquire case-isolation lock");
        }
        return 125;
    }
    char previous[256];
    const char *workspace = getenv("STARRY_TEST_TMPDIR");
    struct stat metadata;
    ssize_t length = read(fd, previous, sizeof(previous));
    int valid = length > 1 && previous[length - 1] == '\0' &&
        workspace != NULL && strcmp(previous, workspace) != 0 &&
        stat(workspace, &metadata) == 0 && S_ISDIR(metadata.st_mode);
    if (!valid || lstat(previous, &metadata) == 0 || errno != ENOENT) {
        fprintf(stderr, "CASE_TASK_ISOLATION_FAILED: case workspace was not isolated and removed\n");
        close(fd);
        (void)unlink(LOCK_PATH);
        return 125;
    }
    if (flock(fd, LOCK_UN) != 0) {
        perror("release case-isolation lock");
        close(fd);
        (void)unlink(LOCK_PATH);
        return 125;
    }
    int close_result = close(fd);
    int unlink_result = unlink(LOCK_PATH);
    if (close_result != 0 || unlink_result != 0) {
        fprintf(stderr, "CASE_TASK_ISOLATION_FAILED: cleanup marker\n");
        return 125;
    }
    printf("CASE_TASK_ISOLATION_PASSED\n");
    return 0;
}
