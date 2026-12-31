#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 294
#endif
#ifndef SYS_reboot
#define SYS_reboot 142
#endif
#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif
#ifndef CLONE_NEWPID
#define CLONE_NEWPID 0x20000000
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif

struct clone_args {
    uint64_t flags;
    uint64_t pidfd;
    uint64_t child_tid;
    uint64_t parent_tid;
    uint64_t exit_signal;
    uint64_t stack;
    uint64_t stack_size;
    uint64_t tls;
    uint64_t set_tid;
    uint64_t set_tid_size;
    uint64_t cgroup;
};

#define CAP_SYS_BOOT 22
#define KEXEC_LOAD 104
#define KEXEC_ON_CRASH 0x1
#define KEXEC_PRESERVE_CONTEXT 0x2
#define KEXEC_UNKNOWN_FLAG 0x100
#define KEXEC_ARCH_AARCH64 (183UL << 16)
#define KEXEC_ARCH_RISCV (243UL << 16)
#ifdef __aarch64__
#define KEXEC_ARCH_NATIVE KEXEC_ARCH_AARCH64
#define KEXEC_ARCH_FOREIGN KEXEC_ARCH_RISCV
#elif defined(__riscv)
#define KEXEC_ARCH_NATIVE KEXEC_ARCH_RISCV
#define KEXEC_ARCH_FOREIGN KEXEC_ARCH_AARCH64
#endif
#define KEXEC_SEGMENT_MAX 16
#define KEXEC_FILE_UNLOAD 0x1
#define KEXEC_FILE_ON_CRASH 0x2
#define KEXEC_FILE_NO_INITRAMFS 0x4
#define KEXEC_FILE_UNKNOWN_FLAG 0x40
#define LINUX_REBOOT_MAGIC1 0xfee1dead
#define LINUX_REBOOT_MAGIC2 0x28121969
#define LINUX_REBOOT_CMD_KEXEC 0x45584543

struct kexec_segment {
    const void *buf;
    size_t bufsz;
    const void *mem;
    size_t memsz;
};

static int passed;
static int failed;
static int target_fd = -1;
static int initrd_fd = -1;

#define CHECK(cond, msg) \
    do { \
        if (!(cond)) { \
            printf("  [FAIL] %s (errno=%d %s)\n", (msg), errno, strerror(errno)); \
            failed++; \
        } else { \
            printf("  [OK] %s\n", (msg)); \
            passed++; \
        } \
    } while (0)

static int write_file(const char *path, const char *content)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    size_t len = strlen(content);
    ssize_t written = write(fd, content, len);
    int saved = errno;
    close(fd);
    errno = saved;
    return written == (ssize_t)len ? 0 : -1;
}

static int effective_cap(int cap)
{
    FILE *file = fopen("/proc/self/status", "r");
    if (file == NULL)
        return -1;

    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), file) != NULL) {
        if (strncmp(line, "CapEff:", 7) != 0)
            continue;
        unsigned long long bits = strtoull(line + 7, NULL, 16);
        found = (int)((bits >> cap) & 1);
        break;
    }
    fclose(file);
    return found;
}

static long page_tables_kb(void)
{
    FILE *file = fopen("/proc/meminfo", "r");
    if (file == NULL)
        return -1;
    char line[256];
    long value = -1;
    while (fgets(line, sizeof(line), file) != NULL) {
        if (sscanf(line, "PageTables: %ld kB", &value) == 1)
            break;
    }
    fclose(file);
    return value;
}

static long meminfo_kb(const char *key)
{
    FILE *file = fopen("/proc/meminfo", "r");
    if (file == NULL)
        return -1;
    char line[256];
    long value = -1;
    size_t key_len = strlen(key);
    while (fgets(line, sizeof(line), file) != NULL) {
        if (strncmp(line, key, key_len) == 0 &&
            sscanf(line + key_len, " %ld kB", &value) == 1)
            break;
    }
    fclose(file);
    return value;
}

static long kexec_file_load(int kernel, int initrd, unsigned long cmdline_len,
                            const char *cmdline, long flags)
{
    errno = 0;
    return syscall(SYS_kexec_file_load, kernel, initrd, cmdline_len, cmdline, flags);
}

static long kexec_load_call(unsigned long entry, unsigned long nr_segments,
                            const struct kexec_segment *segments, unsigned long flags)
{
    errno = 0;
    return syscall(KEXEC_LOAD, entry, nr_segments, segments, flags);
}

static int read_small_text(const char *path, char *buf, size_t cap)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    int saved = errno;
    close(fd);
    errno = saved;
    if (n < 0)
        return -1;
    buf[n] = '\0';
    return 0;
}

static void expect_file_text(const char *path, const char *expected, const char *msg)
{
    char buf[64];
    int ok = read_small_text(path, buf, sizeof(buf)) == 0 && strcmp(buf, expected) == 0;
    CHECK(ok, msg);
}

static int find_system_ram(unsigned long *out_start, unsigned long *out_end)
{
    FILE *file = fopen("/proc/iomem", "r");
    if (file == NULL)
        return -1;
    char line[256];
    unsigned long best_start = 0, best_end = 0;
    while (fgets(line, sizeof(line), file) != NULL) {
        unsigned long start = 0, end = 0;
        char label[64];
        if (sscanf(line, "%lx-%lx : %63[^\n]", &start, &end, label) == 3 &&
            strcmp(label, "System RAM") == 0) {
            if (end > start && (end - start) > (best_end - best_start)) {
                best_start = start;
                best_end = end;
            }
        }
    }
    fclose(file);
    if (best_end <= best_start)
        return -1;
    *out_start = best_start;
    *out_end = best_end;
    return 0;
}

static unsigned char *read_fdt_blob(size_t *out_len)
{
    int fd = open("/sys/firmware/fdt", O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return NULL;
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size <= 0) {
        close(fd);
        return NULL;
    }
    size_t len = (size_t)st.st_size;
    unsigned char *buf = malloc(len);
    if (buf == NULL) {
        close(fd);
        return NULL;
    }
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, buf + off, len - off);
        if (n <= 0) {
            free(buf);
            close(fd);
            return NULL;
        }
        off += (size_t)n;
    }
    close(fd);
    *out_len = len;
    return buf;
}

static void check_kexec_load_and_sysfs(void)
{
    struct stat st;
    CHECK(stat("/sys/kernel/kexec/loaded", &st) == 0 && (st.st_mode & 0777) == 0444,
          "/sys/kernel/kexec/loaded exists with mode 0444");
    char link_target[64];
    ssize_t link_len = readlink("/sys/kernel/kexec_loaded", link_target, sizeof(link_target) - 1);
    if (link_len >= 0)
        link_target[link_len] = '\0';
    CHECK(link_len > 0 && strcmp(link_target, "kexec/loaded") == 0,
          "/sys/kernel/kexec_loaded symlinks to kexec/loaded");
    expect_file_text("/sys/kernel/kexec_loaded", "0\n",
                     "/sys/kernel/kexec_loaded reports 0 before load");
    expect_file_text("/sys/kernel/kexec/loaded", "0\n",
                     "/sys/kernel/kexec/loaded reports 0 before load");
    errno = 0;
    CHECK(open("/sys/kernel/kexec/loaded", O_WRONLY | O_CLOEXEC) == -1 && errno == EACCES,
          "/sys/kernel/kexec/loaded rejects write open with EACCES");

    CHECK(kexec_load_call(0, 0, NULL, KEXEC_UNKNOWN_FLAG) == -1 && errno == EINVAL,
          "kexec_load rejects unknown flags with EINVAL");
    CHECK(kexec_load_call(0, 0, NULL, KEXEC_PRESERVE_CONTEXT) == -1 && errno == EINVAL,
          "kexec_load rejects KEXEC_PRESERVE_CONTEXT with EINVAL");
    CHECK(kexec_load_call(0, KEXEC_SEGMENT_MAX + 1, NULL, 0) == -1 && errno == EINVAL,
          "kexec_load rejects nr_segments > 16 with EINVAL");
    CHECK(kexec_load_call(0, 0, NULL, KEXEC_ARCH_FOREIGN) == -1 && errno == EINVAL,
          "kexec_load rejects foreign KEXEC_ARCH with EINVAL");
    CHECK(kexec_load_call(0, 0, NULL, KEXEC_ON_CRASH) == -1 && errno == EOPNOTSUPP,
          "kexec_load rejects KEXEC_ON_CRASH with EOPNOTSUPP");
    CHECK(kexec_load_call(0, 1, (const struct kexec_segment *)1, 0) == -1 && errno == EFAULT,
          "kexec_load rejects bad segments pointer with EFAULT");
    CHECK(kexec_load_call(0, 0, NULL, 0) == 0,
          "kexec_load unloads an empty slot without dereferencing segments");

    unsigned long ram_start = 0, ram_end = 0;
    CHECK(find_system_ram(&ram_start, &ram_end) == 0, "locate System RAM from /proc/iomem");
    size_t fdt_len = 0;
    unsigned char *fdt = read_fdt_blob(&fdt_len);
    CHECK(fdt != NULL && fdt_len > 40, "read boot FDT from /sys/firmware/fdt");
    if (fdt == NULL || ram_end <= ram_start)
        return;

    unsigned long page_base = (ram_start + 0x100000UL) & ~0xfffUL;
    size_t fdt_memsz = (fdt_len + 0xfffUL) & ~0xfffUL;

    struct kexec_segment unaligned = {fdt, fdt_len, (const void *)(page_base + 1), fdt_memsz};
    CHECK(kexec_load_call(page_base, 1, &unaligned, 0) == -1 && errno == EADDRNOTAVAIL,
          "kexec_load rejects unaligned mem with EADDRNOTAVAIL");

    struct kexec_segment oob = {fdt, fdt_len, (const void *)0x1000UL, fdt_memsz};
    CHECK(kexec_load_call(0x1000UL, 1, &oob, 0) == -1 && errno == EADDRNOTAVAIL,
          "kexec_load rejects non-RAM destination with EADDRNOTAVAIL");

    struct kexec_segment overlap[2] = {
        {fdt, fdt_len, (const void *)page_base, fdt_memsz + 0x1000UL},
        {fdt, 64, (const void *)(page_base + fdt_memsz), 0x1000UL},
    };
    CHECK(kexec_load_call(page_base, 2, overlap, 0) == -1 && errno == EINVAL,
          "kexec_load rejects overlapping segments with EINVAL");

    struct kexec_segment bad_bufsz = {fdt, 0x2000, (const void *)page_base, 0x1000};
    CHECK(kexec_load_call(page_base, 1, &bad_bufsz, 0) == -1 && errno == EINVAL,
          "kexec_load rejects bufsz > memsz with EINVAL");

#ifdef __riscv
    static const unsigned char non_fdt[64] = {1, 2, 3, 4};
    struct kexec_segment no_fdt = {non_fdt, sizeof(non_fdt), (const void *)page_base, 0x1000};
    CHECK(kexec_load_call(page_base, 1, &no_fdt, 0) == -1 && errno == EINVAL,
          "riscv64 kexec_load requires an FDT segment");
#endif

    struct kexec_segment valid_seg = {fdt, fdt_len, (const void *)page_base, fdt_memsz};
    CHECK(kexec_load_call(page_base, 1, &valid_seg, 0) == 0,
          "kexec_load loads a valid segment with KEXEC_ARCH_DEFAULT");
    expect_file_text("/sys/kernel/kexec_loaded", "1\n",
                     "/sys/kernel/kexec_loaded reports 1 after kexec_load");

    CHECK(kexec_load_call(page_base, 1, &valid_seg, KEXEC_ARCH_NATIVE) == 0,
          "kexec_load replaces image with native KEXEC_ARCH");
    expect_file_text("/sys/kernel/kexec_loaded", "1\n",
                     "/sys/kernel/kexec_loaded stays 1 after replacement");

    struct kexec_segment bad_buf[2] = {
        {fdt, fdt_len, (const void *)page_base, fdt_memsz},
        {(const void *)1, 64, (const void *)(page_base + fdt_memsz), 0x1000},
    };
    CHECK(kexec_load_call(page_base, 2, bad_buf, 0) == -1 && errno == EFAULT,
          "kexec_load rejects bad segment buffer with EFAULT");
    expect_file_text("/sys/kernel/kexec_loaded", "1\n",
                     "failed kexec_load replacement preserves loaded state");

    CHECK(kexec_load_call(0, 0, NULL, 0) == 0,
          "kexec_load unloads the staged raw image");
    expect_file_text("/sys/kernel/kexec_loaded", "0\n",
                     "/sys/kernel/kexec_loaded returns to 0 after unload");

    free(fdt);
}

static void check_kexec_load_disabled_sysctl(void)
{
    expect_file_text("/proc/sys/kernel/kexec_load_disabled", "0\n",
                     "/proc/sys/kernel/kexec_load_disabled starts at 0");

    /* Non-root open(O_WRONLY) must fail with EACCES. */
    pid_t child = fork();
    if (child == 0) {
        if (setresgid(1000, 1000, 1000) != 0 || setresuid(1000, 1000, 1000) != 0)
            _exit(1);
        errno = 0;
        int fd = open("/proc/sys/kernel/kexec_load_disabled", O_WRONLY | O_CLOEXEC);
        _exit((fd == -1 && errno == EACCES) ? 0 : 2);
    }
    int status = 0;
    CHECK(child > 0 && waitpid(child, &status, 0) == child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "non-root open(O_WRONLY) on kexec_load_disabled fails with EACCES");

    static const char *const bad_vals[] = {"0\n", "2\n", "-1\n", "abc\n"};
    for (size_t i = 0; i < sizeof(bad_vals) / sizeof(bad_vals[0]); ++i) {
        errno = 0;
        CHECK(write_file("/proc/sys/kernel/kexec_load_disabled", bad_vals[i]) == -1 &&
                  errno == EINVAL,
              "kexec_load_disabled rejects non-1 write with EINVAL");
    }
    expect_file_text("/proc/sys/kernel/kexec_load_disabled", "0\n",
                     "rejected writes leave kexec_load_disabled at 0");

    CHECK(write_file("/proc/sys/kernel/kexec_load_disabled", "1\n") == 0,
          "writing 1 latches kexec_load_disabled");
    expect_file_text("/proc/sys/kernel/kexec_load_disabled", "1\n",
                     "kexec_load_disabled reads 1 after latch");
    errno = 0;
    CHECK(write_file("/proc/sys/kernel/kexec_load_disabled", "0\n") == -1 && errno == EINVAL,
          "kexec_load_disabled cannot transition back to 0");
    CHECK(write_file("/proc/sys/kernel/kexec_load_disabled", "1\n") == 0,
          "writing 1 again to kexec_load_disabled remains accepted");

    CHECK(kexec_load_call(0, 0, NULL, KEXEC_UNKNOWN_FLAG) == -1 && errno == EPERM,
          "kexec_load_disabled blocks kexec_load with EPERM before flag checks");
    CHECK(kexec_load_call(0, 0, NULL, 0) == -1 && errno == EPERM,
          "kexec_load_disabled blocks kexec_load unload with EPERM");
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNKNOWN_FLAG) == -1 && errno == EPERM,
          "kexec_load_disabled blocks kexec_file_load with EPERM before flag checks");
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == -1 && errno == EPERM,
          "kexec_load_disabled blocks kexec_file_load unload with EPERM");
}

static void expect_errno(const char *msg, int expected)
{
    CHECK(errno == expected, msg);
}

static long reboot_kexec(void)
{
    return syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                   LINUX_REBOOT_CMD_KEXEC, 0);
}

static void check_malformed_targets(void)
{
    static const char *const names[] = {
        "wrong-machine", "wrong-name", "duplicate-note", "rela-outside-file",
        "rela-unaligned-write", "entry-unaligned", "entry-truncated",
#ifdef __riscv
        "entry-long",
#endif
    };

    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); ++i) {
        char path[128];
        snprintf(path, sizeof(path), "/usr/share/kexec/%s.elf", names[i]);
        int fd = open(path, O_RDONLY | O_CLOEXEC);
        CHECK(fd >= 0, path);
        if (fd < 0)
            continue;

        CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
              "install Ready before malformed replacement");
        if (strcmp(names[i], "rela-outside-file") == 0) {
            CHECK(kexec_file_load(fd, -1, 0, NULL, 0) == -1 && errno == EBADF,
                  "initrd fd is checked before deferred RELA validation");
        } else if (strcmp(names[i], "wrong-name") == 0) {
            CHECK(kexec_file_load(fd, -1, 0, NULL, 0) == -1 && errno == ENOEXEC,
                  "private note name is rejected before the initrd fd");
        }
        CHECK(kexec_file_load(fd, initrd_fd, 0, NULL, 0) == -1 && errno == ENOEXEC,
              names[i]);
        long retained = meminfo_kb("MemFree:");
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
              "unload after malformed replacement");
        CHECK(retained >= 0 && meminfo_kb("MemFree:") > retained,
              "unload frees the Ready image retained after rejection");
        close(fd);
    }

#ifdef __riscv
    int compressed = open("/usr/share/kexec/entry-compressed.elf", O_RDONLY | O_CLOEXEC);
    CHECK(compressed >= 0, "open the compressed-entry fixture");
    if (compressed >= 0) {
        CHECK(kexec_file_load(compressed, initrd_fd, 0, NULL, 0) == 0,
              "a complete 16-bit instruction at the RX file boundary loads");
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
              "unload the compressed-entry image");
        close(compressed);
    }
#endif
}

static void exit_owned_pid_namespace(void)
{
    if (getpid() != 1 || effective_cap(CAP_SYS_BOOT) != 1)
        _exit(1);
    _exit(reboot_kexec() == -1 && errno == EINVAL ? 0 : 2);
}

static void exit_descendant_user_namespace(void)
{
    if (getpid() != 1 || effective_cap(CAP_SYS_BOOT) != 1)
        _exit(1);
    if (syscall(SYS_unshare, CLONE_NEWUSER) != 0)
        _exit(2);
    if (effective_cap(CAP_SYS_BOOT) != 1)
        _exit(3);
    _exit(reboot_kexec() == -1 && errno == EPERM ? 0 : 4);
}

static void check_namespace_child(long child, const char *msg)
{
    int status;
    CHECK(child > 0 && waitpid(child, &status, 0) == child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0, msg);
}

static void check_namespace_owners(void)
{
    const unsigned long flags = CLONE_NEWUSER | CLONE_NEWPID;
    long child = syscall(SYS_clone, flags | SIGCHLD, 0, 0, 0, 0);
    if (child == 0)
        exit_owned_pid_namespace();
    check_namespace_child(child, "clone(NEWUSER|NEWPID): owned PID 1 returns EINVAL");

    struct clone_args args = {.flags = flags, .exit_signal = SIGCHLD};
    child = syscall(SYS_clone3, &args, sizeof(args));
    if (child == 0)
        exit_owned_pid_namespace();
    check_namespace_child(child, "clone3(NEWUSER|NEWPID): owned PID 1 returns EINVAL");

    // Keep the main test in the initial namespaces so that it can unload Ready.
    child = fork();
    if (child == 0) {
        if (syscall(SYS_unshare, flags) != 0) {
            perror("unshare(NEWUSER|NEWPID)");
            _exit(1);
        }
        CHECK(write_file("/proc/self/uid_map", "0 0 1") == 0,
              "map uid 0 inside the child user namespace");
        CHECK(effective_cap(CAP_SYS_BOOT) == 1,
              "CAP_SYS_BOOT remains effective in the child user namespace");
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNKNOWN_FLAG) == -1,
              "child user namespace fails the permission gate first");
        expect_errno("child user namespace returns EPERM", EPERM);
        CHECK(kexec_load_call(0, 0, NULL, KEXEC_UNKNOWN_FLAG) == -1 && errno == EPERM,
              "child user namespace kexec_load fails permission gate first");
        CHECK(reboot_kexec() == -1 && errno == EPERM,
              "child user capability cannot reboot the active initial PID namespace");

        pid_t owned_child = fork();
        if (owned_child == 0)
            exit_owned_pid_namespace();
        check_namespace_child(owned_child,
                              "unshare(NEWUSER|NEWPID): owned PID 1 returns EINVAL");
        fflush(stdout);
        _exit(failed != 0);
    }
    check_namespace_child(child, "wait for the combined unshare checks");

    child = fork();
    if (child == 0) {
        // PID 1 needs both IDs mapped to create its descendant user namespace.
        if (syscall(SYS_unshare, CLONE_NEWUSER) != 0 ||
            write_file("/proc/self/uid_map", "0 0 1") != 0 ||
            write_file("/proc/self/setgroups", "deny") != 0 ||
            write_file("/proc/self/gid_map", "0 0 1") != 0 ||
            syscall(SYS_unshare, CLONE_NEWPID) != 0)
            _exit(1);
        pid_t pid1 = fork();
        if (pid1 == 0)
            exit_descendant_user_namespace();
        int status;
        if (pid1 <= 0 || waitpid(pid1, &status, 0) != pid1 ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 0)
            _exit(2);
        _exit(0);
    }
    check_namespace_child(
        child, "descendant user namespace cannot reboot owner PID namespace");
}

int main(int argc, char **argv)
{
    printf("[TEST] kexec_file_load ABI and image-slot transaction\n");
    int unsupported = argc > 1 && strcmp(argv[1], "--unsupported") == 0;

    /* The QEMU case uses a full init; the minimal local fixture runs this
     * binary as init and needs procfs for the namespace checks. */
    if (mount("proc", "/proc", "proc", 0, NULL) != 0 && errno != EBUSY)
        printf("  [WARN] procfs is unavailable: %s\n", strerror(errno));

    CHECK(getuid() == 0, "runs as root in the initial user namespace");
    CHECK(effective_cap(CAP_SYS_BOOT) == 1, "has CAP_SYS_BOOT");

    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNKNOWN_FLAG) == -1,
          "unknown flags are rejected");
    expect_errno("unknown flags return EINVAL", EINVAL);

    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_ON_CRASH) == -1,
          "crash-image loading is rejected");
    expect_errno("crash-image loading returns EOPNOTSUPP", EOPNOTSUPP);

    CHECK(kexec_file_load(-1, -1, 0, NULL,
                          KEXEC_FILE_UNLOAD | KEXEC_FILE_ON_CRASH) == -1,
          "unload combined with crash flags is rejected");
    expect_errno("combined flags return EOPNOTSUPP", EOPNOTSUPP);

    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "an empty image slot can be unloaded");

    if (!unsupported) {
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == -1,
              "a missing kernel fd is rejected before reading it");
        expect_errno("missing kernel fd returns EBADF", EBADF);

        CHECK(kexec_file_load(-1, -1, 0, NULL, 0) == -1,
              "a missing kernel fd is rejected with an initrd");
        expect_errno("missing kernel fd with initrd returns EBADF", EBADF);
    }

    target_fd = open("/usr/share/kexec/target.elf", O_RDONLY | O_CLOEXEC);
    CHECK(target_fd >= 0, "open the injected target ELF");
    if (target_fd < 0)
        goto done;

    if (unsupported) {
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == -1,
              "the configuration gate runs before fd resolution");
        expect_errno("a missing kernel fd still returns EOPNOTSUPP in an unsupported topology",
                     EOPNOTSUPP);
        CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == -1,
              "an unsupported device topology rejects a load");
        expect_errno("unsupported topology returns EOPNOTSUPP", EOPNOTSUPP);
        CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
              "unload remains available in an unsupported topology");
        CHECK(kexec_load_call(0, 0, NULL, 0) == 0,
              "kexec_load unload remains available in an unsupported topology");
        struct kexec_segment dummy = {NULL, 0, (const void *)0x1000, 0x1000};
        CHECK(kexec_load_call(0x1000, 1, &dummy, 0) == -1 && errno == EOPNOTSUPP,
              "kexec_load rejects non-empty load in an unsupported topology");
        expect_file_text("/sys/kernel/kexec_loaded", "0\n",
                         "/sys/kernel/kexec_loaded reports 0 in unsupported topology");
        goto done;
    }

    CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
          "warm up the identity page-table path");
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "warm up unload");
    long page_tables_before = page_tables_kb();
    CHECK(page_tables_before >= 0, "read PageTables before the measured load");
    CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
          "load the measured image");
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "unload the measured image");
    long page_tables_after = page_tables_kb();
    printf("PageTables: %ld -> %ld kB\n", page_tables_before, page_tables_after);
    CHECK(page_tables_before >= 0 && page_tables_after == page_tables_before,
          "unload releases identity page-table frames");

    char bad_cmdline[] = "bad\n";
    CHECK(kexec_file_load(target_fd, -1, sizeof(bad_cmdline) - 1, bad_cmdline,
                          KEXEC_FILE_NO_INITRAMFS) == -1,
          "a command line without a trailing NUL is rejected");
    expect_errno("unterminated command line returns EINVAL", EINVAL);

    CHECK(kexec_file_load(target_fd, -1, 1, (const char *)1,
                          KEXEC_FILE_NO_INITRAMFS) == -1,
          "a bad command-line pointer is rejected");
    expect_errno("bad command-line pointer returns EFAULT", EFAULT);

    char cmdline[] = "init=/test2";
    CHECK(kexec_file_load(target_fd, -1, sizeof(cmdline), cmdline, 0) == -1,
          "a missing initrd fd is rejected without NO_INITRAMFS");
    expect_errno("missing initrd fd returns EBADF", EBADF);

    int writer = open("/tmp/kexec-initrd", O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0600);
    CHECK(writer >= 0, "create the initrd fixture");
    if (writer >= 0) {
        CHECK(write(writer, "initrd-payload", 14) == 14, "write the initrd fixture");
        close(writer);
    }
    initrd_fd = open("/tmp/kexec-initrd", O_RDONLY | O_CLOEXEC);
    CHECK(initrd_fd >= 0, "open the initrd");
    if (initrd_fd < 0)
        goto done;

    CHECK(kexec_file_load(target_fd, initrd_fd, sizeof(cmdline), cmdline, 0) == 0,
          "load a valid target and initrd");
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "unload after a valid load");
    check_malformed_targets();

    for (int i = 0; i < 8; i++) {
        CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
              "replace a loaded image");
    }
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "unload after repeated replacements");

    CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
          "load without an initrd when NO_INITRAMFS is set");
    long ready_free = meminfo_kb("MemFree:");
    long ready_tables = page_tables_kb();
    CHECK(kexec_file_load(-1, -1, 0, NULL,
                          KEXEC_FILE_UNLOAD | KEXEC_FILE_ON_CRASH) == -1 &&
              errno == EOPNOTSUPP,
          "UNLOAD|ON_CRASH is rejected with an ordinary image Ready");
    errno = 0;
    long magic_ret = syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, 1,
                             LINUX_REBOOT_CMD_KEXEC, 0);
    CHECK(magic_ret == -1 && errno == EINVAL,
          "a bad reboot magic is rejected before the Ready image is consumed");
    CHECK(kexec_file_load(target_fd, -1, 1, (const char *)1,
                          KEXEC_FILE_NO_INITRAMFS) == -1,
          "a failed replacement is rejected");
    expect_errno("failed replacement returns EFAULT", EFAULT);
    long failed_free = meminfo_kb("MemFree:");
    long failed_tables = page_tables_kb();
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "failed replacement keeps the previous Ready image");
    long unloaded_free = meminfo_kb("MemFree:");
    long unloaded_tables = page_tables_kb();
    printf("Ready memory: free %ld -> %ld -> %ld, tables %ld -> %ld -> %ld\n",
           ready_free, failed_free, unloaded_free, ready_tables, failed_tables,
           unloaded_tables);
    CHECK(failed_free == ready_free && failed_tables == ready_tables,
          "failed replacement drops only its candidate");
    CHECK(unloaded_free > failed_free || unloaded_tables < failed_tables,
          "unload releases the retained Ready image");

    int bad_kernel = open("/etc/passwd", O_RDONLY | O_CLOEXEC);
    CHECK(bad_kernel >= 0, "open a non-ELF kernel candidate");
    if (bad_kernel >= 0) {
        CHECK(kexec_file_load(bad_kernel, -1, sizeof(cmdline), cmdline, 0) == -1,
              "non-ELF kernel is rejected before the initrd");
        expect_errno("non-ELF kernel plus missing initrd returns ENOEXEC", ENOEXEC);
        close(bad_kernel);
    }

    CHECK(reboot_kexec() == -1 && errno == EINVAL,
          "valid reboot magic with an empty slot returns EINVAL");
    CHECK(kexec_file_load(target_fd, -1, 0, NULL, KEXEC_FILE_NO_INITRAMFS) == 0,
          "install Ready so an empty slot cannot mask namespace errors");
    expect_file_text("/sys/kernel/kexec_loaded", "1\n",
                     "/sys/kernel/kexec_loaded reports 1 after kexec_file_load");
    fflush(stdout);
    check_namespace_owners();
    CHECK(kexec_file_load(-1, -1, 0, NULL, KEXEC_FILE_UNLOAD) == 0,
          "unload the final image slot");
    expect_file_text("/sys/kernel/kexec_loaded", "0\n",
                     "/sys/kernel/kexec_loaded returns to 0 after kexec_file_load unload");
    check_kexec_load_and_sysfs();
    check_kexec_load_disabled_sysctl();

done:
    if (target_fd >= 0)
        close(target_fd);
    if (initrd_fd >= 0)
        close(initrd_fd);
    if (failed == 0)
        puts(unsupported ? "KEXEC_ABI_UNSUPPORTED_PASSED"
                         : "KEXEC_ABI_IMAGE_NAMESPACE_PASSED");
    else {
        printf("KEXEC_ABI_FAILED: %d passed, %d failed\n", passed, failed);
        return 1;
    }
    printf("RESULT: %d passed, %d failed\n", passed, failed);
    return 0;
}
