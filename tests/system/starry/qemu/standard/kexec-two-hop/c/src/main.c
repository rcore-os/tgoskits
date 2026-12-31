#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define KEXEC_FILE_NO_INITRAMFS 0x4
#define LINUX_REBOOT_MAGIC1 0xfee1deadUL
#define LINUX_REBOOT_MAGIC2 672274793
#define LINUX_REBOOT_CMD_KEXEC 0x45584543

#define SHARE "/usr/share/kexec-two-hop/"
#define INITRD_PROOF "/boot/config"
#define DISK_PROOF "/var/kexec-two-hop-proof"
#define COLD_TAG "starry.test.kexec=cold"
#define FIRST_CMDLINE "root=/dev/nvme0n1 rw kexec starry.test.kexec=first init=/usr/bin/kexec-two-hop"
#define ARCHIVE_DATA "starry kexec first-hop archive\n"

static _Noreturn void fail(const char *operation)
{
    int error = errno;
    fprintf(stderr, "TWO_HOP_FAILED: %s (errno=%d)\n", operation, error);
    for (;;)
        pause();
}

static void marker(const char *line)
{
    if (puts(line) == EOF || fflush(stdout) == EOF)
        fail("write marker");
}

static int open_file(const char *path, int flags)
{
    int fd = open(path, flags, 0600);
    if (fd < 0)
        fail(path);
    return fd;
}

static void close_file(int fd)
{
    if (close(fd) < 0)
        fail("close file");
}

static void read_file(const char *path, char *data, size_t capacity)
{
    int fd = open_file(path, O_RDONLY);
    size_t offset = 0;
    for (;;) {
        if (offset == capacity)
            fail("file exceeded read limit");
        ssize_t count = read(fd, data + offset, capacity - offset);
        if (count < 0) {
            if (errno == EINTR)
                continue;
            fail(path);
        }
        if (count == 0)
            break;
        if (memchr(data + offset, '\0', (size_t)count))
            fail("unexpected NUL in text file");
        offset += (size_t)count;
    }
    close_file(fd);
    data[offset] = '\0';
}

static void expect_text(const char *path, const char *expected)
{
    char data[128];
    read_file(path, data, sizeof(data));
    if (strcmp(data, expected) != 0)
        fail(path);
}

static void require_nvme_root(void)
{
    FILE *mounts = fopen("/proc/mounts", "r");
    if (!mounts)
        fail("open mounts");
    char *line = NULL;
    size_t capacity = 0;
    int found = 0;
    while (getline(&line, &capacity, mounts) != -1) {
        char device[64], path[64], type[16];
        if (sscanf(line, "%63s %63s %15s", device, path, type) == 3 && strcmp(path, "/") == 0) {
            found = strcmp(device, "/dev/nvme0n1") == 0 && strcmp(type, "ext4") == 0;
            break;
        }
    }
    free(line);
    if (ferror(mounts) || fclose(mounts) != 0 || !found)
        fail("expected ext4 root on /dev/nvme0n1");
}

static void write_disk_proof(const char *data, int flags)
{
    int fd = open_file(DISK_PROOF, O_WRONLY | flags);
    size_t remaining = strlen(data);
    while (remaining != 0) {
        ssize_t count = write(fd, data, remaining);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0)
            fail("write NVMe proof");
        data += count;
        remaining -= (size_t)count;
    }
    if (fsync(fd) < 0)
        fail("fsync NVMe proof");
    close_file(fd);
}

static _Noreturn void switch_kernel(const char *elf, int initrd, size_t len,
                                   const char *cmdline, unsigned long flags, const char *stage)
{
    int kernel = open_file(elf, O_RDONLY);
    if (syscall(SYS_kexec_file_load, kernel, initrd, len, cmdline, flags) != 0)
        fail("kexec_file_load");
    close_file(kernel);
    if (initrd >= 0)
        close_file(initrd);
    // Keep a second user task alive during admission, then retry the same
    // loaded image without another kexec_file_load. EOF releases the child.
    int gate[2];
    if (pipe(gate) != 0)
        fail("pipe");
    pid_t child = fork();
    if (child < 0)
        fail("fork");
    if (child == 0) {
        char byte;
        close(gate[1]);
        _exit(read(gate[0], &byte, 1) == 0 ? 0 : 1);
    }
    close_file(gate[0]);
    if (syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                LINUX_REBOOT_CMD_KEXEC, NULL) != -1 || errno != EBUSY)
        fail("expected EBUSY while child is live");
    close_file(gate[1]);
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        fail("waitpid");
    sync();
    marker(stage);
    syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_KEXEC, NULL);
    fail("reboot(CMD_KEXEC) returned to the old kernel");
}

int main(void)
{
    static const char first_write[] = "NVMe disk from kernel B\n";
    static const char mapped_write[] = "NVMe mmap from kernel B\n";
    _Static_assert(sizeof(first_write) == sizeof(mapped_write), "in-place overwrite");
    static const char second_write[] = "NVMe write from the second target\n";
    char cmdline[4097];
    if (getpid() != 1)
        fail("expected PID 1");
    read_file("/proc/cmdline", cmdline, sizeof(cmdline));
    require_nvme_root();

    if (strstr(cmdline, " " COLD_TAG " ")) {
        int existing = open(INITRD_PROOF, O_RDONLY);
        if (existing >= 0 || errno != ENOENT)
            fail("first-hop archive proof already present on cold NVMe root");
        switch_kernel(SHARE "first.elf", open_file(SHARE "first.cpio", O_RDONLY),
                      sizeof(FIRST_CMDLINE), FIRST_CMDLINE, 0, "TWO_HOP_SWITCH_1");
    }
    if (strcmp(cmdline, FIRST_CMDLINE "\n") == 0) {
        // The data-only archive supplied /boot/config, migrated onto NVMe at boot.
        expect_text(INITRD_PROOF, ARCHIVE_DATA);
        write_disk_proof(first_write, O_CREAT | O_EXCL);
        expect_text(DISK_PROOF, first_write);
        // Keep a shared writable mapping alive through sync and handoff.
        // The next kernel must see its bytes without relying on munmap/exit.
        int fd = open_file(DISK_PROOF, O_RDWR);
        size_t len = sizeof(mapped_write) - 1;
        void *mapping = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (mapping == MAP_FAILED)
            fail("mmap NVMe proof");
        close_file(fd);
        memcpy(mapping, mapped_write, len);
        switch_kernel(SHARE "second.elf", -1, 0, (const char *)UINTPTR_MAX,
                      KEXEC_FILE_NO_INITRAMFS, "TWO_HOP_SWITCH_2");
    }
    if (strcmp(cmdline, "\n") != 0)
        fail("the second target must have an exactly empty command line");

    // This file persists on NVMe: only the second boot's own log can tell
    // whether it took an archive. Do not infer it from the disk contents.
    expect_text(INITRD_PROOF, ARCHIVE_DATA);
    expect_text(DISK_PROOF, mapped_write);
    write_disk_proof(second_write, O_TRUNC);
    expect_text(DISK_PROOF, second_write);
    marker("KEXEC_SECOND_HOP_OK");
    for (;;)
        pause();
}
