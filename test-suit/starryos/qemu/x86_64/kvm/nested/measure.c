// Measure end-to-end QEMU wall time and check evidence from the guest.
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int64_t now(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) { perror("clock_gettime"); exit(1); }
    return (int64_t)ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

static int run(int kvm, unsigned sample)
{
    int pipefd[2], status;
    if (pipe(pipefd)) return 1;
    int64_t start = now();
    pid_t child = fork();
    if (child == -1) return 1;
    if (!child) {
        close(pipefd[0]);
        if (dup2(pipefd[1], STDOUT_FILENO) == -1) _exit(126);
        close(pipefd[1]);
        const char *args[] = {
            "./lib/ld-linux-x86-64.so.2", "--library-path", "./lib",
            "./qemu-system-x86_64", "-L", ".", "-machine",
            kvm ? "pc,kernel-irqchip=off" : "pc", "-cpu",
            "486,vme=off,kvmclock=off,kvm-nopiodelay=off,kvm-asyncpf=off,"
            "kvm-steal-time=off,kvm-pv-eoi=off,kvmclock-stable-bit=off",
            "-m", "8M",
            "-smp", "1", "-nodefaults", "-no-reboot", "-display", "none",
            "-serial", "none", "-monitor", "none", "-bios", "guest.bin",
            "-debugcon", "stdio", "-device", "isa-debug-exit,iobase=0xf4,iosize=1",
            kvm ? "-enable-kvm" : "-accel", kvm ? NULL : "tcg", NULL,
        };
        execv(args[0], (char *const *)args);
        perror("execv");
        _exit(127);
    }
    close(pipefd[1]);
    char out[5] = {0};
    size_t have = 0;
    while (have < sizeof(out)-1) {
        ssize_t len = read(pipefd[0], out + have, sizeof(out)-1-have);
        if (len < 0 && errno == EINTR) continue;
        if (len <= 0) break;
        have += len;
    }
    close(pipefd[0]);
    while (waitpid(child, &status, 0) < 0) if (errno != EINTR) return 1;
    int64_t usec = now() - start;
    int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    printf("mode=%s sample=%u guest=%s code=%d us=%lld\n", kvm ? "kvm" : "tcg",
           sample, out, code, (long long)usec);
    fflush(stdout);
    return code != 85 || have != 3 || memcmp(out, "FQK", 3) != 0 || usec <= 0;
}

int main(void)
{
    if (setenv("QEMU_MODULE_DIR", "/q", 1)) return 1;
    for (unsigned i = 0; i <= 5; i++) {
        if (run(!(i & 1), i) || run(i & 1, i)) return 1;
    }
    puts("QEMU_NESTED_KVM_PASSED");
    return 0;
}
