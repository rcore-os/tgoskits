#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void) {
    pid_t parent_tid = 0;
    long child = syscall(SYS_clone, CLONE_PARENT_SETTID | SIGCHLD,
                         0UL, &parent_tid, 0UL, 0UL);
    if (child < 0) {
        perror("clone");
        return 1;
    }
    if (child == 0) {
        _exit(0);
    }

    int status;
    pid_t waited;
    do {
        waited = waitpid((pid_t)child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited < 0) {
        perror("waitpid");
        return 1;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0 || parent_tid != child) {
        fputs("clone trigger did not exit cleanly or publish its child PID\n", stderr);
        return 1;
    }
    printf("%lu\n", (unsigned long)&parent_tid);
    return 0;
}
