#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#define KEXEC_LOAD 104
#define KEXEC_ARCH_AARCH64 (183UL << 16)
#define KEXEC_ARCH_RISCV (243UL << 16)
#define LINUX_REBOOT_MAGIC1 0xfee1deadUL
#define LINUX_REBOOT_MAGIC2 0x28121969UL
#define LINUX_REBOOT_CMD_KEXEC 0x45584543UL

#define TARGET_BIN "/usr/share/kexec-load-boot/target.bin"
#define DISK_PROOF "/var/kexec-load-boot-proof"
#define COLD_TAG "starry.test.kexec_load=cold"
#define LOADED_TAG "starry.test.kexec_load=loaded"

#ifdef __aarch64__
#define KEXEC_ARCH_NATIVE KEXEC_ARCH_AARCH64
#define TARGET_CMDLINE \
    "root=/dev/nvme0n1 rw kexec console=ttyAMA0 starry.test.kexec_load=loaded init=/usr/bin/kexec-load-boot"
#elif defined(__riscv)
#define KEXEC_ARCH_NATIVE KEXEC_ARCH_RISCV
#define TARGET_CMDLINE \
    "root=/dev/nvme0n1 rw kexec console=ttyS0 starry.test.kexec_load=loaded init=/usr/bin/kexec-load-boot"
#else
#error "kexec-load-boot supports only aarch64 and riscv64"
#endif

struct kexec_segment {
    const void *buf;
    size_t bufsz;
    const void *mem;
    size_t memsz;
};

static _Noreturn void fail(const char *operation)
{
    int error = errno;
    fprintf(stderr, "KEXEC_LOAD_BOOT_FAILED: %s (errno=%d %s)\n",
            operation, error, strerror(error));
    fflush(stderr);
    for (;;)
        pause();
}

static void marker(const char *line)
{
    if (puts(line) == EOF || fflush(stdout) == EOF)
        fail("write marker");
}

static uint32_t read_be32(const unsigned char *p)
{
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static void write_be32(unsigned char *p, uint32_t v)
{
    p[0] = (unsigned char)(v >> 24);
    p[1] = (unsigned char)(v >> 16);
    p[2] = (unsigned char)(v >> 8);
    p[3] = (unsigned char)v;
}

static uint64_t read_le64(const unsigned char *p)
{
    uint64_t v = 0;
    for (int i = 0; i < 8; i++)
        v |= (uint64_t)p[i] << (i * 8);
    return v;
}

static size_t align_up(size_t value, size_t align)
{
    return (value + align - 1) & ~(align - 1);
}

static unsigned char *read_whole_file(const char *path, size_t *out_len)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        fail(path);
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size <= 0)
        fail("fstat");
    size_t len = (size_t)st.st_size;
    unsigned char *buf = malloc(len);
    if (!buf)
        fail("malloc");
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, buf + off, len - off);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            fail("read");
        off += (size_t)n;
    }
    close(fd);
    *out_len = len;
    return buf;
}

static void read_small_text(const char *path, char *buf, size_t cap)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        fail(path);
    size_t off = 0;
    for (;;) {
        if (off + 1 >= cap)
            fail("text exceeded capacity");
        ssize_t n = read(fd, buf + off, cap - 1 - off);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0)
            fail(path);
        if (n == 0)
            break;
        off += (size_t)n;
    }
    close(fd);
    buf[off] = '\0';
}

static void expect_text(const char *path, const char *expected)
{
    char buf[128];
    read_small_text(path, buf, sizeof(buf));
    if (strcmp(buf, expected) != 0)
        fail(path);
}

static void require_nvme_root(void)
{
    FILE *mounts = fopen("/proc/mounts", "r");
    if (!mounts)
        fail("open /proc/mounts");
    char *line = NULL;
    size_t cap = 0;
    int found = 0;
    while (getline(&line, &cap, mounts) != -1) {
        char dev[64], mp[64], fstype[16];
        if (sscanf(line, "%63s %63s %15s", dev, mp, fstype) == 3 &&
            strcmp(mp, "/") == 0) {
            found = strcmp(dev, "/dev/nvme0n1") == 0 && strcmp(fstype, "ext4") == 0;
            break;
        }
    }
    free(line);
    if (fclose(mounts) != 0 || !found)
        fail("expected ext4 root on /dev/nvme0n1");
}

static void find_largest_system_ram(uint64_t *out_start, uint64_t *out_end)
{
    FILE *file = fopen("/proc/iomem", "r");
    if (!file)
        fail("open /proc/iomem");
    char line[256];
    uint64_t best_start = 0, best_end = 0;
    while (fgets(line, sizeof(line), file) != NULL) {
        unsigned long long s = 0, e = 0;
        char label[64];
        if (sscanf(line, "%llx-%llx : %63[^\n]", &s, &e, label) == 3 &&
            strcmp(label, "System RAM") == 0) {
            if (e > s && (e - s) > (best_end - best_start)) {
                best_start = (uint64_t)s;
                best_end = (uint64_t)e + 1;
            }
        }
    }
    fclose(file);
    if (best_end <= best_start)
        fail("no System RAM in /proc/iomem");
    *out_start = best_start;
    *out_end = best_end;
}

static unsigned char *patch_fdt_bootargs(const unsigned char *fdt, size_t fdt_len,
                                         const char *new_bootargs, size_t *out_len)
{
    if (fdt_len < 40 || read_be32(fdt) != 0xd00dfeedU)
        fail("invalid FDT header");
    uint32_t totalsize = read_be32(fdt + 4);
    uint32_t off_struct = read_be32(fdt + 8);
    uint32_t off_strings = read_be32(fdt + 12);
    uint32_t off_rsvmap = read_be32(fdt + 16);
    uint32_t size_strings = read_be32(fdt + 32);
    uint32_t size_struct = read_be32(fdt + 36);
    if (totalsize > fdt_len || off_struct + size_struct > totalsize ||
        off_strings + size_strings > totalsize)
        fail("FDT bounds out of range");

    unsigned char *work = malloc(totalsize);
    if (!work)
        fail("malloc FDT work copy");
    memcpy(work, fdt, totalsize);

    size_t pos = off_struct;
    size_t struct_end = off_struct + size_struct;
    int depth = 0;
    int in_chosen = 0;
    size_t prop_len_off = 0;
    uint32_t old_prop_len = 0;
    uint32_t prop_nameoff = 0;
    int found = 0;

    while (pos + 4 <= struct_end) {
        size_t token_off = pos;
        uint32_t token = read_be32(work + pos);
        pos += 4;
        if (token == 1) { /* FDT_BEGIN_NODE */
            const char *name = (const char *)(work + pos);
            size_t nlen = strnlen(name, struct_end - pos);
            if (pos + nlen >= struct_end)
                fail("unterminated FDT node name");
            if (depth == 1 && strcmp(name, "chosen") == 0)
                in_chosen = 1;
            depth++;
            pos = align_up(pos + nlen + 1, 4);
        } else if (token == 2) { /* FDT_END_NODE */
            depth--;
            if (depth == 1)
                in_chosen = 0;
        } else if (token == 3) { /* FDT_PROP */
            if (pos + 8 > struct_end)
                fail("truncated FDT_PROP");
            uint32_t len = read_be32(work + pos);
            uint32_t nameoff = read_be32(work + pos + 4);
            if (nameoff >= size_strings)
                fail("FDT string offset out of range");
            const char *pname = (const char *)(work + off_strings + nameoff);
            size_t next_pos = align_up(pos + 8 + len, 4);
            if (in_chosen && depth == 2 && strcmp(pname, "bootargs") == 0) {
                prop_len_off = pos;
                old_prop_len = len;
                prop_nameoff = nameoff;
                found = 1;
            } else if (in_chosen && depth == 2 &&
                       (strcmp(pname, "linux,initrd-start") == 0 ||
                        strcmp(pname, "linux,initrd-end") == 0)) {
                /* Drop stale cold-boot initrd pointers (matching kexec-tools)
                 * by replacing the property record with FDT_NOP words. */
                for (size_t p = token_off; p < next_pos; p += 4)
                    write_be32(work + p, 4U);
            }
            pos = next_pos;
        } else if (token == 4) { /* FDT_NOP */
            continue;
        } else if (token == 9) { /* FDT_END */
            break;
        } else {
            fail("unknown FDT token");
        }
    }

    if (!found)
        fail("/chosen/bootargs not found in FDT");

    size_t old_padded = align_up(old_prop_len, 4);
    size_t new_len = strlen(new_bootargs) + 1;
    size_t new_padded = align_up(new_len, 4);
    int64_t delta = (int64_t)new_padded - (int64_t)old_padded;
    size_t new_total = (size_t)((int64_t)totalsize + delta);
    unsigned char *out = calloc(1, new_total);
    if (!out)
        fail("calloc patched FDT");

    size_t tail_src = prop_len_off + 8 + old_padded;
    size_t tail_dst = prop_len_off + 8 + new_padded;
    memcpy(out, work, prop_len_off);
    write_be32(out + prop_len_off, (uint32_t)new_len);
    write_be32(out + prop_len_off + 4, prop_nameoff);
    memcpy(out + prop_len_off + 8, new_bootargs, new_len);
    memcpy(out + tail_dst, work + tail_src, totalsize - tail_src);
    free(work);

    write_be32(out + 4, (uint32_t)new_total);
    write_be32(out + 36, (uint32_t)((int64_t)size_struct + delta));
    if (off_strings > off_struct)
        write_be32(out + 12, (uint32_t)((int64_t)off_strings + delta));
    if (off_rsvmap > off_struct)
        write_be32(out + 16, (uint32_t)((int64_t)off_rsvmap + delta));

    *out_len = new_total;
    return out;
}

static void write_and_verify_disk_proof(const char *data)
{
    int fd = open(DISK_PROOF, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0)
        fail("open disk proof");
    size_t len = strlen(data);
    if (write(fd, data, len) != (ssize_t)len || fsync(fd) != 0)
        fail("write/fsync disk proof");
    close(fd);
    expect_text(DISK_PROOF, data);
}

int main(void)
{
    char cmdline[4097];
    if (getpid() != 1)
        fail("expected PID 1");
    read_small_text("/proc/cmdline", cmdline, sizeof(cmdline));
    require_nvme_root();

    if (strstr(cmdline, COLD_TAG) != NULL) {
        expect_text("/sys/kernel/kexec_loaded", "0\n");

        uint64_t ram_start = 0, ram_end = 0;
        find_largest_system_ram(&ram_start, &ram_end);

        size_t kernel_len = 0;
        unsigned char *kernel = read_whole_file(TARGET_BIN, &kernel_len);
        if (kernel_len < 64)
            fail("target.bin too small");
        uint64_t image_size = read_le64(kernel + 16);
        if (image_size < kernel_len)
            image_size = kernel_len;

        size_t fdt_len = 0;
        unsigned char *orig_fdt = read_whole_file("/sys/firmware/fdt", &fdt_len);
        size_t patched_len = 0;
        unsigned char *patched_fdt = patch_fdt_bootargs(orig_fdt, fdt_len, TARGET_CMDLINE, &patched_len);
        free(orig_fdt);

        uint64_t kernel_pa = align_up((size_t)(ram_start + (16ULL << 20)), 2ULL << 20);
        size_t kernel_memsz = align_up(kernel_len, 4096);
        uint64_t dtb_pa = align_up((size_t)(kernel_pa + align_up((size_t)image_size, 2ULL << 20)), 4096);
        size_t dtb_memsz = align_up(patched_len, 4096);

        struct kexec_segment segments[3];
        size_t nr_segments = 0;
        uint64_t entry = kernel_pa;

        segments[nr_segments++] = (struct kexec_segment){
            .buf = kernel,
            .bufsz = kernel_len,
            .mem = (const void *)(uintptr_t)kernel_pa,
            .memsz = kernel_memsz,
        };
        segments[nr_segments++] = (struct kexec_segment){
            .buf = patched_fdt,
            .bufsz = patched_len,
            .mem = (const void *)(uintptr_t)dtb_pa,
            .memsz = dtb_memsz,
        };

#ifdef __aarch64__
        uint64_t stub_pa = align_up((size_t)(dtb_pa + dtb_memsz), 4096);
        if (stub_pa + 4096 > ram_end)
            fail("insufficient System RAM for segments");
        /* Minimal AArch64 purgatory stub: sets x0=dtb_pa, x1..x3=0, br kernel_pa. */
        uint32_t stub[10] = {
            0x580000c0U, /* ldr x0, .+24 (dtb_pa) */
            0x580000e4U, /* ldr x4, .+28 (kernel_pa) */
            0xaa1f03e1U, /* mov x1, xzr */
            0xaa1f03e2U, /* mov x2, xzr */
            0xaa1f03e3U, /* mov x3, xzr */
            0xd61f0080U, /* br x4 */
            (uint32_t)(dtb_pa & 0xffffffffU),
            (uint32_t)(dtb_pa >> 32),
            (uint32_t)(kernel_pa & 0xffffffffU),
            (uint32_t)(kernel_pa >> 32),
        };
        segments[nr_segments++] = (struct kexec_segment){
            .buf = stub,
            .bufsz = sizeof(stub),
            .mem = (const void *)(uintptr_t)stub_pa,
            .memsz = 4096,
        };
        entry = stub_pa;
#else
        if (dtb_pa + dtb_memsz > ram_end)
            fail("insufficient System RAM for segments");
#endif

        if (syscall(KEXEC_LOAD, entry, nr_segments, segments, KEXEC_ARCH_NATIVE) != 0)
            fail("kexec_load");
        expect_text("/sys/kernel/kexec_loaded", "1\n");

        sync();
        marker("KEXEC_LOAD_SWITCH_1");
        syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                LINUX_REBOOT_CMD_KEXEC, NULL);
        fail("reboot(CMD_KEXEC) returned to old kernel");
    }

    if (strstr(cmdline, LOADED_TAG) == NULL)
        fail("loaded kernel missing expected bootargs tag");

    expect_text("/sys/kernel/kexec_loaded", "0\n");
    write_and_verify_disk_proof("kexec_load target NVMe write OK\n");
    marker("KEXEC_LOAD_BOOT_OK");
    for (;;)
        pause();
}
