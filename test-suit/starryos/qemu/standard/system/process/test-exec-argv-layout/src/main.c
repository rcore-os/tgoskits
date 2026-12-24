#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_arguments(int argc, char **argv)
{
    const char *marker = getenv("ARGV_LAYOUT_MARKER");
    if (argc != 4 || strcmp(argv[2], "ordinary argument") != 0 ||
        argv[3][0] != '\0' || argv[4] != NULL ||
        marker == NULL || strcmp(marker, "preserved") != 0) {
        fprintf(stderr, "FAIL: unexpected arguments or environment\n");
        return 1;
    }

    for (int i = 0; i + 1 < argc; i++) {
        if ((uintptr_t)argv[i + 1] != (uintptr_t)argv[i] + strlen(argv[i]) + 1) {
            fprintf(stderr, "FAIL: %s argument strings are not contiguous in index order at %d\n",
                    argv[1], i);
            return 1;
        }
    }

    printf("PASS: %s preserved contiguous arguments and environment\n", argv[1]);
    return 0;
}

static int check_exec(const char *path, int use_execveat)
{
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        char *args[] = {
            (char *)path,
            use_execveat ? "--execveat" : "--execve",
            "ordinary argument",
            "",
            NULL,
        };
        char *env[] = { "ARGV_LAYOUT_MARKER=preserved", NULL };
        if (use_execveat) {
            syscall(SYS_execveat, AT_FDCWD, path, args, env, 0);
        } else {
            syscall(SYS_execve, path, args, env);
        }
        perror(args[1]);
        _exit(1);
    }

    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited < 0) {
        perror("waitpid");
        return 1;
    }
    return !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

int main(int argc, char **argv)
{
    if (argc > 1) {
        return check_arguments(argc, argv);
    }

    int execve_failed = check_exec(argv[0], 0);
    int execveat_failed = check_exec(argv[0], 1);
    return execve_failed || execveat_failed;
}
