/*
 * test-rdev-nvme — root block device node /dev/nvme0n1.
 *
 * starry has no real block backend for the root mount, but tools that resolve
 * the root device by scanning /dev (notably busybox `rdev`, which stats "/",
 * takes its st_dev, then looks for a block node in /dev whose st_rdev matches)
 * need such a node to exist. The kernel exposes /dev/nvme0n1 as a placeholder
 * block device whose rdev equals the root filesystem's st_dev. Real I/O is
 * unsupported (read/write return EIO) so it never masquerades as a working
 * disk.
 *
 * This is the kernel-side regression for busybox_rdev printing
 * `/dev/nvme0n1 /`.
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

int main(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], "--geometry-only") == 0) {
        TEST_START("physical block geometry");
        check_geometry(argv[2]);
        TEST_DONE();
    }

    TEST_START("rdev: /dev/nvme0n1 root block device");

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

        /* RootBlk returns EIO on real I/O — it is a resolver placeholder, not a
         * working disk; it must not silently succeed for dd/blkid/fsck. */
        int fd = open("/dev/nvme0n1", O_RDONLY);
        CHECK(fd >= 0, "open /dev/nvme0n1 O_RDONLY");
        if (fd >= 0) {
            char buf[16];
            errno = 0;
            ssize_t n = read(fd, buf, sizeof buf);
            CHECK(n < 0 && errno == EIO,
                  "read /dev/nvme0n1 returns EIO (placeholder, no fake disk I/O)");
            close(fd);
        }
    }

    TEST_DONE();
}
