/* Post-switch init: prove the guest-built kernel owns the machine, then
 * report the self-build kexec completion marker. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <unistd.h>

static void finish(void)
{
    sync();
    reboot(RB_POWER_OFF);
    for (;;)
        pause();
}

static int expect_root(void)
{
    FILE *mounts = fopen("/proc/mounts", "r");
    if (!mounts)
        return 1;
    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), mounts)) {
        char device[64], path[64], type[32];
        if (sscanf(line, "%63s %63s %31s", device, path, type) == 3 && strcmp(path, "/") == 0) {
            found = strcmp(device, "/dev/nvme0n1") == 0;
            break;
        }
    }
    fclose(mounts);
    return found ? 0 : 1;
}

int main(void)
{
    if (getpid() != 1) {
        fprintf(stderr, "SELFBUILD_KEXEC_FAILED: verify must run as init\n");
        finish();
    }
    mount("proc", "/proc", "proc", 0, NULL);
    mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
    if (expect_root()) {
        fprintf(stderr, "SELFBUILD_KEXEC_FAILED: root is not /dev/nvme0n1\n");
        finish();
    }
    const char *proof = "/var/kexec-selfbuild-proof";
    FILE *out = fopen(proof, "w");
    if (!out || fputs("selfbuild kexec proof\n", out) == EOF || fclose(out) != 0) {
        fprintf(stderr, "SELFBUILD_KEXEC_FAILED: write proof\n");
        finish();
    }
    char data[64] = { 0 };
    FILE *in = fopen(proof, "r");
    if (!in || !fgets(data, sizeof(data), in) || strcmp(data, "selfbuild kexec proof\n") != 0) {
        fprintf(stderr, "SELFBUILD_KEXEC_FAILED: read proof\n");
        finish();
    }
    fclose(in);
    puts("SELFBUILD_KEXEC_OK");
    fflush(stdout);
    finish();
    return 0;
}
