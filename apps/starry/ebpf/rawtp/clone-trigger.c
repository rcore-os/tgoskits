#define _GNU_SOURCE
#include <inttypes.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
    const unsigned long flags = CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | SIGCHLD;
    int parent_tid = 0;
    int child_tid = 0;
    int status;

    printf("rawtp-trigger: flags=0x%lx stack=0 parent_tid=%" PRIuPTR "\n",
           flags, (uintptr_t)&parent_tid);
    fflush(stdout);

    /* StarryOS takes child_tid before TLS on x86_64 and LoongArch64. */
#if defined(__x86_64__) || defined(__loongarch64)
    long child = syscall(SYS_clone, flags, 0UL, &parent_tid, &child_tid, 0UL);
#else
    long child = syscall(SYS_clone, flags, 0UL, &parent_tid, 0UL, &child_tid);
#endif
    if (child == 0)
        _exit(child_tid == getpid() ? 0 : 1);
    if (child < 0 || waitpid(child, &status, 0) != child ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0 || parent_tid != child) {
        fputs("RAWTP_CLONE_FAILED\n", stderr);
        return 1;
    }
    printf("RAWTP_CLONE_OK child_pid=%ld parent_tid_value=%d\n", child, parent_tid);
    return 0;
}
