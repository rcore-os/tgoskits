#define _GNU_SOURCE
#include "test_framework.h"

#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define FDT_MAGIC_BE 0xd00dfeedU
#define FDT_HEADER_SIZE 40U

#define STATX_TYPE_BIT 0x00000001U
#define STATX_MODE_BIT 0x00000002U
#define STATX_UID_BIT  0x00000008U
#define STATX_GID_BIT  0x00000010U
#define STATX_SIZE_BIT 0x00000200U

struct statx_ts_abi {
    int64_t tv_sec;
    uint32_t tv_nsec;
    int32_t __reserved;
};

struct statx_abi {
    uint32_t stx_mask;
    uint32_t stx_blksize;
    uint64_t stx_attributes;
    uint32_t stx_nlink;
    uint32_t stx_uid;
    uint32_t stx_gid;
    uint16_t stx_mode;
    uint16_t __spare0[1];
    uint64_t stx_ino;
    uint64_t stx_size;
    uint64_t stx_blocks;
    uint64_t stx_attributes_mask;
    struct statx_ts_abi stx_atime;
    struct statx_ts_abi stx_btime;
    struct statx_ts_abi stx_ctime;
    struct statx_ts_abi stx_mtime;
    uint32_t stx_rdev_major;
    uint32_t stx_rdev_minor;
    uint32_t stx_dev_major;
    uint32_t stx_dev_minor;
    uint64_t stx_mnt_id;
    uint32_t stx_dio_mem_align;
    uint32_t stx_dio_offset_align;
    uint64_t __spare3[12];
};

static long sys_statx_path(const char *path, struct statx_abi *stx)
{
    memset(stx, 0, sizeof(*stx));
    return syscall(
        SYS_statx,
        AT_FDCWD,
        path,
        0,
        STATX_TYPE_BIT | STATX_MODE_BIT | STATX_UID_BIT | STATX_GID_BIT | STATX_SIZE_BIT,
        stx
    );
}

static int sys_openat_path(const char *path, int flags)
{
    return (int)syscall(SYS_openat, AT_FDCWD, path, flags, 0);
}

static int read_all_dynamic(int fd, size_t chunk, char **out_buf, size_t *out_len)
{
    size_t cap = chunk > 4096 ? chunk : 4096;
    size_t len = 0;
    char *buf = malloc(cap + 1);
    if (!buf) {
        *out_buf = NULL;
        *out_len = 0;
        return -1;
    }

    for (;;) {
        if (cap - len < chunk) {
            size_t new_cap = cap;
            while (new_cap - len < chunk) {
                if (new_cap > SIZE_MAX / 2 - 1) {
                    free(buf);
                    errno = ENOMEM;
                    *out_buf = NULL;
                    *out_len = 0;
                    return -1;
                }
                new_cap *= 2;
            }
            char *next = realloc(buf, new_cap + 1);
            if (!next) {
                free(buf);
                *out_buf = NULL;
                *out_len = 0;
                return -1;
            }
            buf = next;
            cap = new_cap;
        }

        ssize_t n = (ssize_t)syscall(SYS_read, fd, buf + len, chunk);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            free(buf);
            *out_buf = NULL;
            *out_len = 0;
            return -1;
        }
        if (n == 0) {
            buf[len] = '\0';
            *out_buf = buf;
            *out_len = len;
            return 0;
        }
        len += (size_t)n;
    }
}

#if !defined(__x86_64__)
static ssize_t read_all_chunked(int fd, uint8_t *buf, size_t cap, size_t chunk)
{
    size_t total = 0;
    while (total < cap) {
        size_t req = cap - total;
        if (req > chunk) {
            req = chunk;
        }
        ssize_t n = (ssize_t)syscall(SYS_read, fd, buf + total, req);
        if (n < 0) {
            return -1;
        }
        if (n == 0) {
            return (ssize_t)total;
        }
        total += (size_t)n;
    }
    /* Confirm EOF or report overflow with ENOBUFS. */
    uint8_t extra = 0;
    ssize_t tail = (ssize_t)syscall(SYS_read, fd, &extra, 1);
    if (tail != 0) {
        errno = ENOBUFS;
        return -1;
    }
    return (ssize_t)total;
}

static uint32_t read_be32(const uint8_t *p)
{
    return ((uint32_t)p[0] << 24) |
           ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) |
           (uint32_t)p[3];
}

static void check_present_fdt(void)
{
    struct statx_abi fdt_stx;
    CHECK(sys_statx_path("/sys/firmware/fdt", &fdt_stx) == 0,
          "statx(/sys/firmware/fdt) succeeds");
    CHECK(S_ISREG(fdt_stx.stx_mode), "/sys/firmware/fdt is a regular file");
    CHECK((fdt_stx.stx_mode & 0777) == 0400, "/sys/firmware/fdt mode is 0400");
    CHECK(fdt_stx.stx_uid == 0 && fdt_stx.stx_gid == 0,
          "/sys/firmware/fdt owned by root:root");
    CHECK(fdt_stx.stx_size >= FDT_HEADER_SIZE && fdt_stx.stx_size <= 16U * 1024U * 1024U,
          "/sys/firmware/fdt st_size is a valid DTB size");

    /* Write opens must fail with EACCES even for root (kernfs_fop_open). */
    CHECK_ERR(sys_openat_path("/sys/firmware/fdt", O_WRONLY), EACCES,
              "root open(/sys/firmware/fdt, O_WRONLY) fails with EACCES");
    CHECK_ERR(sys_openat_path("/sys/firmware/fdt", O_RDWR), EACCES,
              "root open(/sys/firmware/fdt, O_RDWR) fails with EACCES");

    int fd = sys_openat_path("/sys/firmware/fdt", O_RDONLY);
    CHECK(fd >= 0, "root open(/sys/firmware/fdt, O_RDONLY) succeeds");

    if (fd >= 0) {
        CHECK_RET(syscall(SYS_lseek, fd, 0, SEEK_END), (long)fdt_stx.stx_size,
                  "lseek(/sys/firmware/fdt, 0, SEEK_END) equals st_size");
        CHECK_RET(syscall(SYS_lseek, fd, 0, SEEK_SET), 0,
                  "lseek(/sys/firmware/fdt, 0, SEEK_SET) returns 0");

        size_t blob_cap = (size_t)fdt_stx.stx_size;
        uint8_t *blob = malloc(blob_cap);
        CHECK(blob != NULL, "allocate buffer for /sys/firmware/fdt");
        if (blob) {
            ssize_t nread = read_all_chunked(fd, blob, blob_cap, 4096);
            CHECK(nread == (ssize_t)blob_cap,
                  "full chunked read of /sys/firmware/fdt matches st_size");
            if (nread == (ssize_t)blob_cap && blob_cap >= FDT_HEADER_SIZE) {
                uint32_t magic = read_be32(blob);
                uint32_t totalsize = read_be32(blob + 4);
                CHECK(magic == FDT_MAGIC_BE,
                      "/sys/firmware/fdt begins with FDT_MAGIC (0xd00dfeed)");
                CHECK((uint64_t)totalsize == fdt_stx.stx_size,
                      "/sys/firmware/fdt header totalsize matches st_size");

                uint8_t slice[8] = {0};
                CHECK_RET(syscall(SYS_pread64, fd, slice, sizeof(slice), 4), 8,
                          "pread64(/sys/firmware/fdt, off=4, len=8) returns 8");
                CHECK(memcmp(slice, blob + 4, sizeof(slice)) == 0,
                      "pread64 slice matches full DTB content");
            }
            free(blob);
        }

        CHECK_ERR(syscall(SYS_write, fd, "x", 1), EBADF,
                  "write on O_RDONLY /sys/firmware/fdt fd fails with EBADF");
        CHECK_CLEANUP(syscall(SYS_close, fd) == 0, "close /sys/firmware/fdt fd");
    }

    /* Unprivileged user must receive EACCES on mode 0400 /sys/firmware/fdt. */
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork unprivileged /sys/firmware/fdt child");
    if (child == 0) {
        if (syscall(SYS_setresgid, 65534, 65534, 65534) != 0 ||
            syscall(SYS_setresuid, 65534, 65534, 65534) != 0) {
            _exit(30);
        }
        errno = 0;
        if (sys_openat_path("/sys/firmware/fdt", O_RDONLY) != -1 || errno != EACCES) {
            _exit(31);
        }
        _exit(0);
    }
    if (child > 0) {
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "unprivileged open(/sys/firmware/fdt, O_RDONLY) fails with EACCES");
    }
}
#endif

#if defined(__x86_64__) || defined(__loongarch__)
static void check_absent_fdt(void)
{
    struct statx_abi fdt_stx;
    CHECK_ERR(sys_statx_path("/sys/firmware/fdt", &fdt_stx), ENOENT,
              "non-FDT platform statx(/sys/firmware/fdt) fails with ENOENT");
    CHECK_ERR(sys_openat_path("/sys/firmware/fdt", O_RDONLY), ENOENT,
              "non-FDT platform open(/sys/firmware/fdt) fails with ENOENT");
}
#endif

static int parse_hex_field(const char *s, size_t len, uint64_t *out)
{
    if (len < 8 || len > 16) {
        return -1;
    }
    uint64_t val = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)s[i];
        uint64_t digit;
        if (c >= '0' && c <= '9') {
            digit = (uint64_t)(c - '0');
        } else if (c >= 'a' && c <= 'f') {
            digit = (uint64_t)(c - 'a' + 10);
        } else {
            return -1;
        }
        val = (val << 4) | digit;
    }
    *out = val;
    return 0;
}

struct iomem_summary {
    int line_count;
    int ram_count;
    int nonzero_ram_count;
    int all_masked;
    int format_ok;
    int sorted_disjoint_ok;
};

static struct iomem_summary parse_iomem(const char *text, size_t len)
{
    struct iomem_summary s = {
        .line_count = 0,
        .ram_count = 0,
        .nonzero_ram_count = 0,
        .all_masked = 1,
        .format_ok = 1,
        .sorted_disjoint_ok = 1,
    };

    uint64_t prev_end = 0;
    int have_prev = 0;
    const char *p = text;
    const char *end = text + len;

    while (p < end) {
        const char *nl = memchr(p, '\n', (size_t)(end - p));
        if (!nl) {
            s.format_ok = 0;
            break;
        }
        size_t line_len = (size_t)(nl - p);
        const char *dash = memchr(p, '-', line_len);
        const char *sep = dash ? strstr(dash + 1, " : ") : NULL;
        if (!dash || !sep || sep >= nl) {
            s.format_ok = 0;
            break;
        }

        uint64_t start_addr = 0;
        uint64_t end_addr = 0;
        size_t start_len = (size_t)(dash - p);
        size_t end_len = (size_t)(sep - (dash + 1));
        if (parse_hex_field(p, start_len, &start_addr) != 0 ||
            parse_hex_field(dash + 1, end_len, &end_addr) != 0 ||
            start_addr > end_addr) {
            s.format_ok = 0;
            break;
        }

        const char *label = sep + 3;
        size_t label_len = (size_t)(nl - label);
        if (label_len == 0) {
            s.format_ok = 0;
            break;
        }

        if (!(start_len == 8 && end_len == 8 &&
              memcmp(p, "00000000-00000000 : ", 20) == 0)) {
            s.all_masked = 0;
            if (have_prev && start_addr <= prev_end) {
                s.sorted_disjoint_ok = 0;
            }
            prev_end = end_addr;
            have_prev = 1;
        }

        if (label_len == strlen("System RAM") &&
            memcmp(label, "System RAM", label_len) == 0) {
            s.ram_count++;
            if (end_addr > start_addr) {
                s.nonzero_ram_count++;
            }
        }

        s.line_count++;
        p = nl + 1;
    }

    if (s.line_count == 0) {
        s.all_masked = 0;
    }
    return s;
}

static int labels_match(const char *a, size_t a_len, const char *b, size_t b_len)
{
    const char *pa = a, *ea = a + a_len;
    const char *pb = b, *eb = b + b_len;
    while (pa < ea && pb < eb) {
        const char *nla = memchr(pa, '\n', (size_t)(ea - pa));
        const char *nlb = memchr(pb, '\n', (size_t)(eb - pb));
        if (!nla || !nlb) {
            return 0;
        }
        const char *sa = strstr(pa, " : ");
        const char *sb = strstr(pb, " : ");
        if (!sa || !sb || sa >= nla || sb >= nlb) {
            return 0;
        }
        size_t la = (size_t)(nla - (sa + 3));
        size_t lb = (size_t)(nlb - (sb + 3));
        if (la != lb || memcmp(sa + 3, sb + 3, la) != 0) {
            return 0;
        }
        pa = nla + 1;
        pb = nlb + 1;
    }
    return pa == ea && pb == eb;
}

static int write_exact_file(const char *path, const char *value)
{
    int fd = sys_openat_path(path, O_WRONLY);
    if (fd < 0) {
        return -1;
    }
    size_t len = strlen(value);
    ssize_t written = (ssize_t)syscall(SYS_write, fd, value, len);
    int close_rc = (int)syscall(SYS_close, fd);
    return (written == (ssize_t)len && close_rc == 0) ? 0 : -1;
}

static void check_proc_iomem(void)
{
    TEST_START("/proc/iomem permissions, format, opener cred capture, and user-ns masking");

    struct statx_abi stx;
    CHECK(sys_statx_path("/proc/iomem", &stx) == 0, "statx(/proc/iomem) succeeds");
    CHECK(S_ISREG(stx.stx_mode), "/proc/iomem is a regular file");
    CHECK((stx.stx_mode & 0777) == 0444, "/proc/iomem mode is 0444");
    CHECK(stx.stx_uid == 0 && stx.stx_gid == 0, "/proc/iomem owned by root:root");
    CHECK(stx.stx_size == 0, "/proc/iomem st_size is 0");

    int priv_fd = sys_openat_path("/proc/iomem", O_RDONLY);
    CHECK(priv_fd >= 0, "root opens /proc/iomem O_RDONLY");

    char *priv_buf = NULL;
    size_t priv_len = 0;
    int priv_read_rc = priv_fd >= 0 ? read_all_dynamic(priv_fd, 64, &priv_buf, &priv_len) : -1;
    CHECK(priv_read_rc == 0 && priv_len > 0, "chunked read of /proc/iomem returns non-empty output");

    const char *priv_text = priv_buf ? priv_buf : "";
    struct iomem_summary priv_sum = parse_iomem(priv_text, priv_len);
    CHECK(priv_sum.format_ok && priv_sum.line_count > 0,
          "all /proc/iomem lines match '%08llx-%08llx : <name>'");
    CHECK(priv_sum.sorted_disjoint_ok,
          "privileged /proc/iomem ranges are strictly ascending and disjoint");
    CHECK(priv_sum.ram_count > 0 && priv_sum.nonzero_ram_count == priv_sum.ram_count,
          "privileged /proc/iomem reports non-zero System RAM ranges");
    CHECK(!priv_sum.all_masked, "privileged /proc/iomem does not mask addresses");

    /* lseek(0) + re-read returns identical content. */
    char *reread_buf = NULL;
    size_t reread_len = 0;
    CHECK(priv_fd >= 0 && syscall(SYS_lseek, priv_fd, 0, SEEK_SET) == 0,
          "lseek(/proc/iomem, 0, SEEK_SET) succeeds");
    int reread_rc = priv_fd >= 0 ? read_all_dynamic(priv_fd, 4096, &reread_buf, &reread_len) : -1;
    CHECK(reread_rc == 0 && reread_len == priv_len &&
          priv_buf != NULL && reread_buf != NULL &&
          memcmp(priv_buf, reread_buf, priv_len) == 0,
          "re-reading /proc/iomem from offset 0 matches first read");
    free(reread_buf);

    /* Root O_WRONLY passes DAC via CAP_DAC_OVERRIDE, then write returns EIO. */
    int wfd = sys_openat_path("/proc/iomem", O_WRONLY);
    CHECK(wfd >= 0, "root open(/proc/iomem, O_WRONLY) succeeds via CAP_DAC_OVERRIDE");
    if (wfd >= 0) {
        CHECK_ERR(syscall(SYS_write, wfd, "x", 1), EIO,
                  "write(/proc/iomem) fails with EIO (pde_write without proc_write)");
        CHECK_CLEANUP(syscall(SYS_close, wfd) == 0, "close root writable /proc/iomem fd");
    }

    /* Child 1: drop to UID/GID 65534 (loses CAP_SYS_ADMIN and CAP_DAC_OVERRIDE). */
    fflush(NULL);
    pid_t unpriv_child = fork();
    CHECK(unpriv_child >= 0, "fork unprivileged /proc/iomem child");
    if (unpriv_child == 0) {
        if (syscall(SYS_setresgid, 65534, 65534, 65534) != 0 ||
            syscall(SYS_setresuid, 65534, 65534, 65534) != 0) {
            _exit(10);
        }

        /* Inherited priv_fd retains opener's CAP_SYS_ADMIN (file_ns_capable). */
        char *inh_buf = NULL;
        size_t inh_len = 0;
        if (syscall(SYS_lseek, priv_fd, 0, SEEK_SET) != 0) {
            _exit(11);
        }
        if (read_all_dynamic(priv_fd, 256, &inh_buf, &inh_len) != 0 ||
            inh_len != priv_len || !priv_buf || memcmp(inh_buf, priv_buf, priv_len) != 0) {
            free(inh_buf);
            _exit(12);
        }
        free(inh_buf);

        /* Fresh open by UID 65534 must mask all addresses to 00000000-00000000. */
        int ufd = sys_openat_path("/proc/iomem", O_RDONLY);
        if (ufd < 0) {
            _exit(13);
        }
        char *ubuf = NULL;
        size_t ulen = 0;
        int u_rc = read_all_dynamic(ufd, 128, &ubuf, &ulen);
        syscall(SYS_close, ufd);
        if (u_rc != 0 || ulen == 0) {
            free(ubuf);
            _exit(14);
        }
        struct iomem_summary usum = parse_iomem(ubuf, ulen);
        if (!usum.format_ok || !usum.all_masked || usum.line_count != priv_sum.line_count ||
            usum.ram_count != priv_sum.ram_count || usum.nonzero_ram_count != 0 ||
            !labels_match(priv_text, priv_len, ubuf, ulen)) {
            free(ubuf);
            _exit(15);
        }
        free(ubuf);

        /* Unprivileged O_WRONLY must fail with EACCES. */
        errno = 0;
        if (sys_openat_path("/proc/iomem", O_WRONLY) != -1 || errno != EACCES) {
            _exit(16);
        }
        _exit(0);
    }
    if (unpriv_child > 0) {
        int status = 0;
        CHECK(waitpid(unpriv_child, &status, 0) == unpriv_child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "unprivileged child: inherited fd keeps addresses, fresh open masks to 00000000-00000000, O_WRONLY -> EACCES");
    }

    /* Child 2: root with local CAP_SYS_ADMIN inside a non-initial user namespace
     * must STILL see masked addresses (requires CAP_SYS_ADMIN in &init_user_ns). */
    fflush(NULL);
    pid_t userns_child = fork();
    CHECK(userns_child >= 0, "fork child user-namespace /proc/iomem observer");
    if (userns_child == 0) {
        if (setgroups(0, NULL) != 0) {
            _exit(20);
        }
        if (syscall(SYS_unshare, CLONE_NEWUSER) != 0) {
            _exit(21);
        }
        if (write_exact_file("/proc/self/setgroups", "deny\n") != 0 ||
            write_exact_file("/proc/self/uid_map", "0 0 1\n") != 0 ||
            write_exact_file("/proc/self/gid_map", "0 0 1\n") != 0) {
            _exit(22);
        }
        int nsfd = sys_openat_path("/proc/iomem", O_RDONLY);
        if (nsfd < 0) {
            _exit(23);
        }
        char *nsbuf = NULL;
        size_t nslen = 0;
        int ns_rc = read_all_dynamic(nsfd, 256, &nsbuf, &nslen);
        syscall(SYS_close, nsfd);
        if (ns_rc != 0 || nslen == 0) {
            free(nsbuf);
            _exit(24);
        }
        struct iomem_summary nssum = parse_iomem(nsbuf, nslen);
        if (!nssum.format_ok || !nssum.all_masked || nssum.line_count != priv_sum.line_count ||
            !labels_match(priv_text, priv_len, nsbuf, nslen)) {
            free(nsbuf);
            _exit(25);
        }
        free(nsbuf);
        _exit(0);
    }
    if (userns_child > 0) {
        int status = 0;
        CHECK(waitpid(userns_child, &status, 0) == userns_child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "child user namespace with local CAP_SYS_ADMIN still sees masked /proc/iomem");
    }

    free(priv_buf);
    if (priv_fd >= 0) {
        CHECK_CLEANUP(syscall(SYS_close, priv_fd) == 0, "close privileged /proc/iomem fd");
    }
}

static int firmware_dir_has_fdt(void)
{
    DIR *dir = opendir("/sys/firmware");
    if (!dir) {
        return -1;
    }
    int found = 0;
    struct dirent *ent;
    while ((ent = readdir(dir)) != NULL) {
        if (strcmp(ent->d_name, "fdt") == 0) {
            found = 1;
            break;
        }
    }
    closedir(dir);
    return found;
}

static void check_sysfs_firmware_fdt(void)
{
    TEST_START("/sys/firmware and /sys/firmware/fdt presence, permissions, and DTB integrity");

    struct statx_abi dir_stx;
    CHECK(sys_statx_path("/sys/firmware", &dir_stx) == 0, "statx(/sys/firmware) succeeds");
    CHECK(S_ISDIR(dir_stx.stx_mode), "/sys/firmware is a directory");
    CHECK((dir_stx.stx_mode & 0777) == 0755, "/sys/firmware mode is 0755");
    CHECK(dir_stx.stx_uid == 0 && dir_stx.stx_gid == 0, "/sys/firmware owned by root:root");

    int listed = firmware_dir_has_fdt();

#if defined(__x86_64__)
    CHECK(listed == 0, "x86_64 /sys/firmware does not list fdt");
    check_absent_fdt();
#elif defined(__loongarch__)
    CHECK(listed == 0 || listed == 1, "loongarch64 /sys/firmware directory is readable");
    if (listed == 1) {
        check_present_fdt();
    } else {
        check_absent_fdt();
    }
#else
    CHECK(listed == 1, "FDT platform /sys/firmware lists fdt");
    check_present_fdt();
#endif
}

int main(void)
{
    check_proc_iomem();
    check_sysfs_firmware_fdt();
    TEST_DONE();
}
