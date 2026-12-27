#define _GNU_SOURCE
#include "test_framework.h"
#include <ctype.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * /proc/<pid>/mountinfo 回归测试。
 *
 * 触发背景 (为什么写这个测例):
 *   glances / psutil 优先解析 /proc/pid/mountinfo (而非 /proc/mounts) 来发现挂载点,
 *   再对每个挂载点 statfs() 填 FILE SYS 区块。starry 此前没有 /proc/pid/mountinfo,
 *   glances FILE SYS 区块无法渲染。内核现按 Linux fs/proc_namespace.c show_mountinfo
 *   布局导出该文件。
 *
 * Linux show_mountinfo 每行布局 (man 5 proc §/proc/[pid]/mountinfo):
 *   id parent major:minor root mount_point mount_options [optional...] - fstype source super_opts
 *   "-" 是可选字段的终止符, 其后紧跟 fstype / mount source / super options。
 *
 * 断言:
 *   1. /proc/self/mountinfo 可打开 (修复前不存在 -> 打不开)。
 *   2. 文件非空。
 *   3-13. 根挂载点 "/" 的行满足 show_mountinfo 布局的每个字段约束。
 *   14. 伪文件系统挂载可见 (/proc, fstype proc)。
 *   15-33. 传播类型可选字段 shared:N / master:N 存在/清除回归
 *          (task 2.6: live optional fields + stale-field removal after
 *           propagation-type changes and detach)。
 */

#define MOUNTINFO_PATH "/proc/self/mountinfo"
#define MOUNTS_PATH "/proc/self/mounts"
#define ROOT_MOUNT_SOURCE "/dev/nvme0n1"
#define SOURCE_TEST_DIR "/mountinfo_source"
#define SOURCE_TEST_NAME "mountinfo-source"

/* 隔离挂载树路径 — 唯一, 不与根挂载或其他测试的字符串重合。*/
#define REG26_SRC "/reg26_src"
#define REG26_BND "/reg26_bnd"
#define MAGIC_BND "/tmp/mountinfo_mgc_bind"

#ifndef MS_MGC_VAL
#define MS_MGC_VAL 0xC0ED0000UL
#endif

typedef struct {
    int have_line; /* 找到 mount_point == "/" 的行 */
    int ntok_before; /* 分隔符 "-" 之前的令牌数 */
    int have_sep;
    char id[32];
    char parent[32];
    char majmin[32];
    char root[64];
    char opts[160];
    char fstype[48];
    char source[160];
    char super_opts[160];
} rootline_t;

static int all_digits(const char *s)
{
    if (!s || !*s)
        return 0;
    for (; *s; s++)
        if (!isdigit((unsigned char)*s))
            return 0;
    return 1;
}

/* 形如 "N:N", 冒号两侧均为非空数字串。*/
static int valid_majmin(const char *s)
{
    const char *colon = strchr(s, ':');
    if (!colon || colon == s || colon[1] == '\0')
        return 0;
    for (const char *p = s; p < colon; p++)
        if (!isdigit((unsigned char)*p))
            return 0;
    for (const char *p = colon + 1; *p; p++)
        if (!isdigit((unsigned char)*p))
            return 0;
    return 1;
}

static void copy_tok(char *dst, size_t cap, const char *src)
{
    if (!src) {
        dst[0] = '\0';
        return;
    }
    snprintf(dst, cap, "%s", src);
}

/* ---- task 2.6 helpers ---- */

/* Read /proc/self/mountinfo into buf. Returns bytes read or -1 on error. */
static int read_mountinfo_into(char *buf, size_t size)
{
    FILE *f = fopen(MOUNTINFO_PATH, "r");
    if (!f)
        return -1;
    size_t n = fread(buf, 1, size - 1, f);
    fclose(f);
    buf[n] = '\0';
    return (int)n;
}

/* Find a mountinfo line whose mount_point (field 5) equals `mp`.
 * Returns 1 on found (line in `out`), 0 if not found. */
static int find_line_by_mp(const char *mp, char *out, size_t out_sz)
{
    char buf[65536];
    if (read_mountinfo_into(buf, sizeof buf) < 0)
        return 0;
    char *save = buf;
    char *line;
    while ((line = strtok_r(save, "\n", &save)) != NULL) {
        char toks_buf[1024];
        strncpy(toks_buf, line, sizeof toks_buf - 1);
        toks_buf[sizeof toks_buf - 1] = '\0';
        char *toks[64];
        int n = 0;
        for (char *p = strtok(toks_buf, " \t"); p && n < 64;
             p = strtok(NULL, " \t"))
            toks[n++] = p;
        if (n > 4 && strcmp(toks[4], mp) == 0) {
            snprintf(out, out_sz, "%s", line);
            return 1;
        }
    }
    return 0;
}

static int mountinfo_source_by_mp(const char *mp, char *out, size_t out_sz)
{
    char line[1024];
    if (!find_line_by_mp(mp, line, sizeof line))
        return 0;

    char *tokens[64];
    int count = 0;
    for (char *token = strtok(line, " \t"); token && count < 64;
         token = strtok(NULL, " \t"))
        tokens[count++] = token;

    for (int i = 0; i + 2 < count; i++) {
        if (strcmp(tokens[i], "-") == 0) {
            copy_tok(out, out_sz, tokens[i + 2]);
            return 1;
        }
    }
    return 0;
}

static int mounts_source_by_mp(const char *mp, char *out, size_t out_sz)
{
    FILE *f = fopen(MOUNTS_PATH, "r");
    if (!f)
        return 0;

    char line[1024];
    int found = 0;
    while (fgets(line, sizeof line, f)) {
        char *source = strtok(line, " \t\n");
        char *mountpoint = strtok(NULL, " \t\n");
        if (source && mountpoint && strcmp(mountpoint, mp) == 0) {
            copy_tok(out, out_sz, source);
            found = 1;
            break;
        }
    }
    fclose(f);
    return found;
}

/* Check whether a line contains a given optional-field prefix
 * (e.g. "shared:" or "master:").  0 = absent, 1 = present, -1 = parse error. */
static int line_has_field(const char *line, const char *prefix)
{
    if (!line)
        return -1;
    char search[64];
    snprintf(search, sizeof search, " %s", prefix);
    return strstr(line, search) != NULL;
}

/* Extract optional-field numeric ID for prefix (e.g. "shared:" → 37).
 * Returns 0 if not found, 1 on success (value stored in *id). */
static int extract_optional_id(const char *line, const char *prefix,
                               unsigned long *id)
{
    if (!line)
        return 0;
    char search[64];
    snprintf(search, sizeof search, " %s", prefix);
    const char *p = strstr(line, search);
    if (!p)
        return 0;
    p += strlen(search);
    char *end;
    *id = strtoul(p, &end, 10);
    return end != p && *id > 0;
}

static void check_shared_mount(const char *type, const char *original,
                               const char *alias, const char *child)
{
    struct stat boot_root, alias_root, child_stat;
    struct statvfs before, after, readonly;
    char child_path[128];

    CHECK(statvfs(original, &before) == 0, "read boot mount attributes");
    CHECK(mkdir(alias, 0755) == 0, "create mount target");
    CHECK(mount(type, alias, type, MS_RDONLY, NULL) == 0,
          "mount the registered filesystem read-only");
    CHECK(stat(original, &boot_root) == 0 && stat(alias, &alias_root) == 0 &&
              boot_root.st_dev == alias_root.st_dev &&
              boot_root.st_ino == alias_root.st_ino,
          "boot mount and alias report the same filesystem root");
    snprintf(child_path, sizeof child_path, "%s/%s", alias, child);
    CHECK(stat(child_path, &child_stat) == 0, "alias exposes the real filesystem tree");
    CHECK(statvfs(alias, &readonly) == 0 && (readonly.f_flag & ST_RDONLY),
          "alias is read-only");
    CHECK(statvfs(original, &after) == 0 &&
              !((before.f_flag ^ after.f_flag) & ST_RDONLY),
          "mounting an alias leaves the boot mount's write state unchanged");
    CHECK(umount(alias) == 0, "unmount the alias");
    CHECK(rmdir(alias) == 0, "remove the mount target");
}

static void check_mountinfo_poll_at_alternate_proc_mount(void)
{
    char proc_dir[] = "/tmp/mountinfo-proc-XXXXXX";
    char child_dir[] = "/tmp/mountinfo-child-XXXXXX";
    char path[128];
    char contents[256];
    int fd = -1;
    int proc_mounted = 0;
    int child_mounted = 0;

    if (mkdtemp(proc_dir) == NULL || mkdtemp(child_dir) == NULL) {
        CHECK(0, "create alternate proc and change mountpoints");
        goto cleanup;
    }
    proc_mounted = mount("proc", proc_dir, "proc", 0, NULL) == 0;
    CHECK(proc_mounted, "mount proc at an alternate location");
    if (!proc_mounted)
        goto cleanup;

    snprintf(path, sizeof path, "%s/self/mountinfo", proc_dir);
    fd = open(path, O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "open mountinfo from the alternate proc mount");
    if (fd < 0)
        goto cleanup;
    CHECK(read(fd, contents, sizeof contents) > 0, "read the opened namespace mount table");

    struct pollfd watch = { .fd = fd, .events = POLLPRI };
    CHECK(poll(&watch, 1, 0) == 0, "fresh mountinfo has no pending change");
    child_mounted = mount("tmpfs", child_dir, "tmpfs", 0, NULL) == 0;
    CHECK(child_mounted, "publish a mount change in the same namespace");
    if (child_mounted) {
        CHECK(poll(&watch, 1, 0) == 1 &&
              (watch.revents & (POLLPRI | POLLERR)) == (POLLPRI | POLLERR),
              "alternate proc mountinfo reports the namespace change");
    }

cleanup:
    if (fd >= 0)
        close(fd);
    if (child_mounted)
        CHECK(umount(child_dir) == 0, "unmount the changed directory");
    if (proc_mounted)
        CHECK(umount(proc_dir) == 0, "unmount the alternate proc filesystem");
    rmdir(child_dir);
    rmdir(proc_dir);
}

int main(void)
{
    TEST_START("/proc/self/mountinfo show_mountinfo layout");

    rootline_t rl;
    memset(&rl, 0, sizeof rl);
    int any_line = 0;
    int proc_found = 0;

    FILE *f = fopen(MOUNTINFO_PATH, "r");
    if (f) {
        char line[1024];
        while (fgets(line, sizeof line, f)) {
            char *toks[64];
            int n = 0;
            for (char *p = strtok(line, " \t\n"); p && n < 64;
                 p = strtok(NULL, " \t\n"))
                toks[n++] = p;
            if (n == 0)
                continue;
            any_line = 1;

            /* 定位可选字段终止符 "-"。*/
            int sep = -1;
            for (int i = 0; i < n; i++)
                if (strcmp(toks[i], "-") == 0) {
                    sep = i;
                    break;
                }

            const char *mp = n > 4 ? toks[4] : NULL;

            /* /proc 伪文件系统: 挂载点 /proc 且分隔符后 fstype == proc。*/
            if (mp && strcmp(mp, "/proc") == 0 && sep >= 0 && sep + 1 < n &&
                strcmp(toks[sep + 1], "proc") == 0)
                proc_found = 1;

            if (mp && strcmp(mp, "/") == 0 && !rl.have_line) {
                rl.have_line = 1;
                rl.ntok_before = sep >= 0 ? sep : n;
                rl.have_sep = sep >= 0;
                if (n > 0)
                    copy_tok(rl.id, sizeof rl.id, toks[0]);
                if (n > 1)
                    copy_tok(rl.parent, sizeof rl.parent, toks[1]);
                if (n > 2)
                    copy_tok(rl.majmin, sizeof rl.majmin, toks[2]);
                if (n > 3)
                    copy_tok(rl.root, sizeof rl.root, toks[3]);
                if (n > 5)
                    copy_tok(rl.opts, sizeof rl.opts, toks[5]);
                if (sep >= 0 && sep + 1 < n)
                    copy_tok(rl.fstype, sizeof rl.fstype, toks[sep + 1]);
                if (sep >= 0 && sep + 2 < n)
                    copy_tok(rl.source, sizeof rl.source, toks[sep + 2]);
                if (sep >= 0 && sep + 3 < n)
                    copy_tok(rl.super_opts, sizeof rl.super_opts, toks[sep + 3]);
            }
        }
        fclose(f);
    }

    char msg[256];

    CHECK(f != NULL, MOUNTINFO_PATH " 可打开 (修复前不存在)");
    CHECK(any_line, "mountinfo 至少一行");
    CHECK(rl.have_line, "含根挂载点 \"/\" 的行");

    snprintf(msg, sizeof msg,
             "根行分隔符前 >=6 字段 id/parent/maj:min/root/mp/opts (实际 %d)",
             rl.ntok_before);
    CHECK(rl.ntok_before >= 6, msg);

    snprintf(msg, sizeof msg, "字段1 mount id 为数字 (\"%s\")", rl.id);
    CHECK(all_digits(rl.id), msg);

    snprintf(msg, sizeof msg, "字段2 parent id 为数字 (\"%s\")", rl.parent);
    CHECK(all_digits(rl.parent), msg);

    snprintf(msg, sizeof msg, "字段3 major:minor 形如 N:N (\"%s\")", rl.majmin);
    CHECK(valid_majmin(rl.majmin), msg);

    snprintf(msg, sizeof msg, "字段4 fs 内 root == \"/\" (\"%s\")", rl.root);
    CHECK(strcmp(rl.root, "/") == 0, msg);

    snprintf(msg, sizeof msg, "字段6 mount options 含 rw (\"%s\")", rl.opts);
    CHECK(strstr(rl.opts, "rw") != NULL, msg);

    CHECK(rl.have_sep, "根行含 \"-\" 可选字段分隔符");

    snprintf(msg, sizeof msg, "分隔符后 fstype 非空 (\"%s\")", rl.fstype);
    CHECK(rl.fstype[0] != '\0', msg);

    snprintf(msg, sizeof msg, "分隔符后 mount source 非空 (\"%s\")", rl.source);
    CHECK(rl.source[0] != '\0', msg);

    snprintf(msg, sizeof msg, "根 mountinfo source == %s (\"%s\")",
             ROOT_MOUNT_SOURCE, rl.source);
    CHECK(strcmp(rl.source, ROOT_MOUNT_SOURCE) == 0, msg);

    {
        char source[160] = "";
        CHECK(mounts_source_by_mp("/", source, sizeof source),
              "根挂载存在于 /proc/self/mounts");
        snprintf(msg, sizeof msg, "根 mounts source == %s (\"%s\")",
                 ROOT_MOUNT_SOURCE, source);
        CHECK(strcmp(source, ROOT_MOUNT_SOURCE) == 0, msg);
    }

    snprintf(msg, sizeof msg, "分隔符后 super options 非空 (\"%s\")", rl.super_opts);
    CHECK(rl.super_opts[0] != '\0', msg);

    CHECK(proc_found, "含 /proc (fstype proc) 伪文件系统挂载行");

    mkdir(SOURCE_TEST_DIR, 0755);
    CHECK(mount(SOURCE_TEST_NAME, SOURCE_TEST_DIR, "tmpfs", 0, NULL) == 0,
          "mount tmpfs with a source distinct from fstype");
    {
        char source[160] = "";
        CHECK(mountinfo_source_by_mp(SOURCE_TEST_DIR, source, sizeof source),
              "source test mount exists in mountinfo");
        snprintf(msg, sizeof msg, "tmpfs mountinfo source == %s (\"%s\")",
                 SOURCE_TEST_NAME, source);
        CHECK(strcmp(source, SOURCE_TEST_NAME) == 0, msg);

        source[0] = '\0';
        CHECK(mounts_source_by_mp(SOURCE_TEST_DIR, source, sizeof source),
              "source test mount exists in mounts");
        snprintf(msg, sizeof msg, "tmpfs mounts source == %s (\"%s\")",
                 SOURCE_TEST_NAME, source);
        CHECK(strcmp(source, SOURCE_TEST_NAME) == 0, msg);
    }
    CHECK(umount(SOURCE_TEST_DIR) == 0, "unmount source test tmpfs");

    /* ================================================================
     * task 2.6: 传播类型可选字段 shared:N / master:N
     *         存在/清除回归。
     *
     * 流程:
     *   A) 创建共享挂载 → 断言 shared:N 存在
     *   B) 创建从属挂载 → 断言 master:N 存在且与源的 shared:N 一致
     *   C) 从属变私有   → 断言 master: 消失
     *   D) 共享变私有   → 断言 shared: 消失
     *   E) detach (umount) → 断言行从 mountinfo 消失
     * ================================================================ */

    /* ---- A) 创建共享 tmpfs 挂载 ---- */
    mkdir(REG26_SRC, 0755);
    CHECK(mount("tmpfs", REG26_SRC, "tmpfs", 0, NULL) == 0,
          "mount tmpfs on /reg26_src");
    CHECK(syscall(SYS_mount, NULL, REG26_SRC, NULL, MS_SHARED, NULL) == 0,
          "MS_SHARED on /reg26_src");

    /* 验证 mountinfo 行含 shared:N, 并记下其值供后续 master:N 比对。*/
    {
        char line[1024] = "";
        CHECK(find_line_by_mp(REG26_SRC, line, sizeof line),
              "/reg26_src 行存在于 mountinfo");
        unsigned long src_id = 0;
        CHECK(extract_optional_id(line, "shared:", &src_id),
              "/reg26_src 行含 shared:N");

        /* ---- B) 创建从属 bind 挂载 ---- */
        mkdir(REG26_BND, 0755);
        CHECK(mount(REG26_SRC, REG26_BND, NULL, MS_BIND, NULL) == 0,
              "bind mount /reg26_src → /reg26_bnd");
        CHECK(syscall(SYS_mount, NULL, REG26_BND, NULL, MS_SLAVE, NULL) == 0,
              "MS_SLAVE on /reg26_bnd");

        char line2[1024] = "";
        CHECK(find_line_by_mp(REG26_BND, line2, sizeof line2),
              "/reg26_bnd 行存在于 mountinfo");
        unsigned long master_id = 0;
        CHECK(extract_optional_id(line2, "master:", &master_id),
              "/reg26_bnd 行含 master:N");

        snprintf(msg, sizeof msg,
                 "master:N (%lu) == 源的 shared:N (%lu)",
                 master_id, src_id);
        CHECK(master_id == src_id, msg);

        /* ---- C) 从属变私有 → master: 残留检查 ---- */
        CHECK(syscall(SYS_mount, NULL, REG26_BND, NULL, MS_PRIVATE, NULL) == 0,
              "MS_PRIVATE on /reg26_bnd");
        CHECK(find_line_by_mp(REG26_BND, line, sizeof line),
              "/reg26_bnd 行在 MS_PRIVATE 后仍存在");
        CHECK(!line_has_field(line, "master:"),
              "/reg26_bnd 行在 MS_PRIVATE 后不含 master:");

        /* ---- D) 共享源变私有 → shared: 残留检查 ---- */
        CHECK(syscall(SYS_mount, NULL, REG26_SRC, NULL, MS_PRIVATE, NULL) == 0,
              "MS_PRIVATE on /reg26_src");
        CHECK(find_line_by_mp(REG26_SRC, line, sizeof line),
              "/reg26_src 行在 MS_PRIVATE 后仍存在");
        CHECK(!line_has_field(line, "shared:"),
              "/reg26_src 行在 MS_PRIVATE 后不含 shared:");

        /* ---- E) detach → 行消失 ---- */
        CHECK(umount(REG26_BND) == 0, "umount /reg26_bnd (detach)");
        CHECK(!find_line_by_mp(REG26_BND, line, sizeof line),
              "/reg26_bnd 行在 umount 后消失");

        CHECK(umount(REG26_SRC) == 0, "umount /reg26_src (detach)");
        CHECK(!find_line_by_mp(REG26_SRC, line, sizeof line),
              "/reg26_src 行在 umount 后消失");

        rmdir(REG26_BND);
        rmdir(REG26_SRC);
    }

    check_shared_mount("devtmpfs", "/dev", "/tmp/mountinfo-devtmpfs", "null");
    check_shared_mount("sysfs", "/sys", "/tmp/mountinfo-sysfs", "devices");

    check_mountinfo_poll_at_alternate_proc_mount();

    /* Legacy MS_MGC_VAL (0xC0ED0000) shares bits 18/19 with MS_PRIVATE|MS_SLAVE.
     * Linux path_mount() discards the upper-16 magic before parsing flags. */
    {
        char line[1024] = "";
        rmdir(MAGIC_BND);
        mkdir(MAGIC_BND, 0755);
        errno = 0;
        CHECK(syscall(SYS_mount, MAGIC_BND, MAGIC_BND, NULL,
                      MS_SILENT | MS_MGC_VAL | MS_BIND | MS_REC, NULL) == 0,
              "MS_MGC_VAL | MS_BIND | MS_REC succeeds");
        CHECK(find_line_by_mp(MAGIC_BND, line, sizeof line),
              "MS_MGC_VAL bind mount appears in mountinfo");
        errno = 0;
        CHECK(syscall(SYS_mount, NULL, MAGIC_BND, NULL,
                      MS_PRIVATE | MS_SLAVE, NULL) == -1 && errno == EINVAL,
              "conflicting MS_PRIVATE | MS_SLAVE still rejected with EINVAL");
        CHECK(umount(MAGIC_BND) == 0, "umount MS_MGC_VAL bind mount");
        rmdir(MAGIC_BND);
    }

    TEST_DONE(72);
}
