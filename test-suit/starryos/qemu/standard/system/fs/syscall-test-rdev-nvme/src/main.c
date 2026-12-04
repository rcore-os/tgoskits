/*
 * Verify that the NVMe node represents the ext4 root device. Tools such as
 * busybox rdev find it by comparing the mount's st_dev with the device node's
 * st_rdev. The same node also permits read-only access to its on-disk data.
 */

#include "test_framework.h"

#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>

/* These Linux block requests are absent from some libc headers. */
#define TEST_BLKPBSZGET _IO(0x12, 123)
#define TEST_BLKGETZONESZ _IOR(0x12, 132, uint32_t)
#define TEST_BLKGETNRZONES _IOR(0x12, 133, uint32_t)

/* Query the real physical node through the syscall boundary. Sentinels catch
 * writing bytes with the wrong ABI width, independently of the returned value. */
static void check_geometry(const char *path)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "open physical block geometry endpoint");
    if (fd < 0)
        return;

    struct { uint64_t value, guard; } bytes = {0, UINT64_C(0x1122334455667788)};
    struct { unsigned long value, guard; } sectors = {0, 0x12345678UL};
    CHECK(syscall(SYS_ioctl, fd, BLKGETSIZE64, &bytes.value) == 0,
          "BLKGETSIZE64 returns byte capacity");
    CHECK(syscall(SYS_ioctl, fd, BLKGETSIZE, &sectors.value) == 0,
          "BLKGETSIZE returns 512-byte sector count");
    CHECK(bytes.guard == UINT64_C(0x1122334455667788) && sectors.guard == 0x12345678UL,
          "capacity requests preserve the adjacent ABI-width sentinels");
    CHECK(bytes.value > 0 && bytes.value % 512 == 0 && bytes.value / 512 == sectors.value,
          "byte capacity equals the unsigned-long count of 512-byte sectors");

    struct { uint32_t value, guard; } query[5];
    const unsigned long requests[] = {BLKSSZGET, TEST_BLKPBSZGET, BLKROGET,
                                      TEST_BLKGETZONESZ, TEST_BLKGETNRZONES};
    for (size_t i = 0; i < sizeof requests / sizeof requests[0]; i++) {
        query[i].value = UINT32_MAX;
        query[i].guard = UINT32_C(0x89abcdef);
        CHECK(syscall(SYS_ioctl, fd, requests[i], &query[i].value) == 0,
              "physical sector, readonly and conventional-zone query succeeds");
        CHECK(query[i].guard == UINT32_C(0x89abcdef),
              "32-bit geometry query preserves adjacent bytes");
        errno = 0;
        CHECK(syscall(SYS_ioctl, fd, requests[i], NULL) == -1 && errno == EFAULT,
              "geometry query rejects an invalid output pointer with EFAULT");
    }
    uint32_t logical = query[0].value, physical = query[1].value;
    CHECK(logical >= 512 && (logical & (logical - 1)) == 0,
          "logical sector size is a power of two of at least 512 bytes");
    CHECK(logical != 0 && physical >= logical && physical % logical == 0,
          "physical sector size is a multiple of logical sector size");
    CHECK(logical != 0 && bytes.value % logical == 0,
          "capacity is aligned to the logical sector size");
    CHECK(query[2].value <= 1, "readonly status is a boolean int");
    CHECK(query[3].value == 0 && query[4].value == 0,
          "a conventional QEMU disk reports no zones");
    errno = 0;
    CHECK(syscall(SYS_ioctl, fd, BLKGETSIZE64, NULL) == -1 && errno == EFAULT,
          "64-bit capacity rejects an invalid output pointer");
    errno = 0;
    CHECK(syscall(SYS_ioctl, fd, BLKGETSIZE, NULL) == -1 && errno == EFAULT,
          "unsigned-long capacity rejects an invalid output pointer");
    close(fd);
}

/* The x86 QEMU profile provides a 1 MiB zero disk whose LBA 8 always fails.
 * Start 17 bytes before that page boundary so the first successful transfer
 * remains distinguishable from a later media error, including through the cache. */
static void check_read_failure_prefix(const char *path)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "open physical disk with a deterministic later read error");
    if (fd < 0)
        return;
    uint64_t size = 0;
    CHECK(syscall(SYS_ioctl, fd, BLKGETSIZE64, &size) == 0 && size == 1048576,
          "fault disk capacity matches the declared QEMU fixture");
    unsigned char buffer[64];
    memset(buffer, 0xa5, sizeof buffer);
    ssize_t count = syscall(SYS_pread64, fd, buffer, sizeof buffer, 4096 - 17);
    CHECK(count == 17, "pread returns the completed prefix before the failed block");
    int prefix_zero = 1, tail_untouched = 1;
    for (size_t i = 0; i < sizeof buffer; i++) {
        if (i < 17 && buffer[i] != 0) prefix_zero = 0;
        if (i >= 17 && buffer[i] != 0xa5) tail_untouched = 0;
    }
    CHECK(prefix_zero && tail_untouched,
          "pread copies exactly the known zero prefix, preserving the failed suffix");
    CHECK(syscall(SYS_lseek, fd, 0, SEEK_CUR) == 0,
          "positioned partial reads preserve the descriptor cursor");
    errno = 0;
    CHECK(syscall(SYS_pread64, fd, buffer, sizeof buffer, 4096) == -1 && errno == EIO,
          "a failure before any progress returns EIO");
    CHECK(syscall(SYS_lseek, fd, 4096 - 17, SEEK_SET) == 4096 - 17,
          "seek to the last successful prefix");
    memset(buffer, 0xa5, sizeof buffer);
    count = syscall(SYS_read, fd, buffer, sizeof buffer);
    CHECK(count == 17, "read reports the same completed prefix");
    CHECK(syscall(SYS_lseek, fd, 0, SEEK_CUR) == 4096,
          "sequential partial read advances only by the delivered prefix");
    errno = 0;
    CHECK(syscall(SYS_read, fd, buffer, sizeof buffer) == -1 && errno == EIO,
          "the next sequential read reports the media failure");
    CHECK(syscall(SYS_lseek, fd, 0, SEEK_CUR) == 4096,
          "a failed sequential read does not advance the cursor");
    close(fd);
}

int main(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], "--geometry-only") == 0) {
        TEST_START("physical block geometry");
        check_geometry(argv[2]);
        TEST_DONE();
    }

    if (argc == 3 && strcmp(argv[1], "--fault-only") == 0) {
        TEST_START("physical block partial read");
        check_read_failure_prefix(argv[2]);
        TEST_DONE();
    }

    TEST_START("rdev: /dev/nvme0n1 root block device");
#ifdef __x86_64__
    check_read_failure_prefix("/dev/nvme1n1");
#endif

    struct stat root_st, nvme_st;
    CHECK(stat("/", &root_st) == 0, "stat / (root mount)");

    int have_nvme = (stat("/dev/nvme0n1", &nvme_st) == 0);
    CHECK(have_nvme, "stat /dev/nvme0n1 (root block device node exists)");
    if (have_nvme) {
        check_geometry("/dev/nvme0n1");
        CHECK(S_ISBLK(nvme_st.st_mode), "/dev/nvme0n1 is a block device (S_ISBLK)");
        CHECK(nvme_st.st_rdev == root_st.st_dev,
              "/dev/nvme0n1 st_rdev == root filesystem st_dev (busybox rdev resolves \"/\" -> /dev/nvme0n1)");

        struct statx root_stx, nvme_stx;
        int have_root_stx = (syscall(SYS_statx, AT_FDCWD, "/", 0,
                                    STATX_BASIC_STATS, &root_stx) == 0);
        int have_nvme_stx = (syscall(SYS_statx, AT_FDCWD, "/dev/nvme0n1", 0,
                                    STATX_BASIC_STATS, &nvme_stx) == 0);
        CHECK(have_root_stx, "statx / (root mount)");
        CHECK(have_nvme_stx, "statx /dev/nvme0n1");
        if (have_root_stx && have_nvme_stx) {
            CHECK(root_stx.stx_dev_major == nvme_stx.stx_rdev_major &&
                  root_stx.stx_dev_minor == nvme_stx.stx_rdev_minor,
                  "statx root device matches block node major/minor");
            CHECK(root_stx.stx_dev_major == major(root_st.st_dev) &&
                  root_stx.stx_dev_minor == minor(root_st.st_dev),
                  "statx and stat expose the same root device");
        }

        int fd = open("/dev/nvme0n1", O_RDONLY);
        CHECK(fd >= 0, "open /dev/nvme0n1 O_RDONLY");
        if (fd >= 0) {
            unsigned char aligned[512];
            unsigned char magic[2];
            // The ext4 superblock begins at 1024; s_magic is at byte 56.
            ssize_t count = pread(fd, aligned, sizeof(aligned), 1024);
            CHECK(count == (ssize_t)sizeof(aligned), "read one full root device sector");
            ssize_t short_count = pread(fd, magic, sizeof(magic), 1024 + 56);
            CHECK(short_count == (ssize_t)sizeof(magic) && magic[0] == 0x53 && magic[1] == 0xef,
                  "unaligned read returns ext4 superblock magic");
            if (count == (ssize_t)sizeof(aligned) && short_count == (ssize_t)sizeof(magic)) {
                CHECK(magic[0] == aligned[56] && magic[1] == aligned[57],
                      "aligned and unaligned reads agree");
            }
            close(fd);
        }
    }

    TEST_DONE();
}
