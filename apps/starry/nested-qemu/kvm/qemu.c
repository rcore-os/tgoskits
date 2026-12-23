// Run the same guest and validate its byte stream in both deployment modes.
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include "qemu.h"

int boot_qemu(int kvm)
{
    int pipefd[2], status;
    if (pipe(pipefd)) { perror("pipe"); return 1; }
    pid_t child = fork();
    if (child == -1) {
        perror("fork");
        close(pipefd[0]);
        close(pipefd[1]);
        return 1;
    }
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
    int read_error = 0;
    while (have < sizeof(out)-1) {
        ssize_t len = read(pipefd[0], out + have, sizeof(out)-1-have);
        if (len < 0 && errno == EINTR) continue;
        if (len < 0) { read_error = errno; break; }
        if (len == 0) break;
        have += len;
    }
    close(pipefd[0]);
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) { perror("waitpid"); return 1; }
    }
    int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    if (read_error || code != 85 || have != 3 || memcmp(out, "FQK", 3)) {
        fprintf(stderr, "inner QEMU %s: bytes=%zu guest=%s exit=%d read_error=%d\n",
                kvm ? "kvm" : "tcg", have, out, code, read_error);
        return 1;
    }
    return 0;
}
