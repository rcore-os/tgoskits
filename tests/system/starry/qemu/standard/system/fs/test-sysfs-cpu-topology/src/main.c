#define _GNU_SOURCE
#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <sched.h>
#include <unistd.h>

#define MAX_CPUS 64
#define MAX_LEAVES 16

static ssize_t read_file_raw(const char *path, char *buf, size_t cap)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = '\0';
    return n;
}

static int read_file(const char *path, char *buf, size_t cap)
{
    ssize_t n = read_file_raw(path, buf, cap);
    if (n < 0)
        return -1;
    while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == '\r'))
        buf[--n] = '\0';
    return 0;
}


static int dir_exists(const char *path)
{
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

static void check_single_line_attr(const char *path, const char *want)
{
    char raw[256] = "";
    char msg[320];
    ssize_t n = read_file_raw(path, raw, sizeof raw);
    snprintf(msg, sizeof msg, "%s is readable", path);
    CHECK(n >= 0, msg);
    if (n < 0)
        return;
    snprintf(msg, sizeof msg, "%s ends with single newline", path);
    CHECK(n >= 1 && raw[n - 1] == '\n' && (n < 2 || raw[n - 2] != '\n'), msg);
    if (n >= 1 && raw[n - 1] == '\n')
        raw[n - 1] = '\0';
    snprintf(msg, sizeof msg, "%s == \"%s\"", path, want);
    CHECK(strcmp(raw, want) == 0, msg);
}

static unsigned long long parse_cpulist(const char *s, int *count)
{
    unsigned long long set = 0;
    const char *p = s;
    while (*p) {
        char *end = NULL;
        long a = strtol(p, &end, 10);
        if (end == p)
            break;
        long b = a;
        p = end;
        if (*p == '-') {
            p++;
            b = strtol(p, &end, 10);
            if (end == p)
                break;
            p = end;
        }
        for (long c = a; c <= b && c < MAX_CPUS; c++) {
            if (c >= 0)
                set |= (1ULL << c);
        }
        if (*p == ',')
            p++;
    }
    int n = 0;
    for (int i = 0; i < MAX_CPUS; i++) {
        if (set & (1ULL << i))
            n++;
    }
    if (count)
        *count = n;
    return set;
}

static unsigned long long parse_cpumask_hex(const char *s)
{
    unsigned long long set = 0;
    int groups = 1;
    for (const char *q = s; *q; q++) {
        if (*q == ',')
            groups++;
    }
    const char *p = s;
    for (int g = groups - 1; g >= 0; g--) {
        char *end = NULL;
        unsigned long val = strtoul(p, &end, 16);
        if (g * 32 < 64)
            set |= ((unsigned long long)val) << (g * 32);
        p = end;
        if (*p == ',')
            p++;
    }
    return set;
}

enum arch { ARCH_X86_64, ARCH_AARCH64, ARCH_LOONGARCH64, ARCH_RISCV64, ARCH_OTHER };

static enum arch detect_arch(void)
{
    struct utsname u;
    if (uname(&u) != 0)
        return ARCH_OTHER;
    printf("  uname machine: %s\n", u.machine);
    if (strstr(u.machine, "x86_64") || strstr(u.machine, "amd64"))
        return ARCH_X86_64;
    if (strstr(u.machine, "aarch64") || strstr(u.machine, "arm64"))
        return ARCH_AARCH64;
    if (strstr(u.machine, "loongarch"))
        return ARCH_LOONGARCH64;
    if (strstr(u.machine, "riscv"))
        return ARCH_RISCV64;
    return ARCH_OTHER;
}

struct leaf {
    int valid;
    long level;
    char type[32];
    int has_size;
    long size_k;
    int has_sharing;
    unsigned long long shared_set;
    int shared_count;
};

struct topo {
    long pkg;
    long die;
    long cluster;
    long core;
    unsigned long long pkg_mask;
    unsigned long long die_mask;
    unsigned long long cluster_mask;
    unsigned long long core_mask;
};

static struct leaf g_leaves[MAX_CPUS][MAX_LEAVES];
static int g_nleaves[MAX_CPUS];
static struct topo g_topo[MAX_CPUS];

static int find_matching_leaf(int cpu, long level, const char *type)
{
    for (int i = 0; i < g_nleaves[cpu]; i++) {
        if (g_leaves[cpu][i].valid && g_leaves[cpu][i].level == level &&
            strcmp(g_leaves[cpu][i].type, type) == 0) {
            return i;
        }
    }
    return -1;
}

static int read_mask_and_list(const char *base, const char *map_name, const char *list_name,
                              unsigned long long *out_mask)
{
    char path[224], map_buf[128] = "", list_buf[128] = "";
    snprintf(path, sizeof path, "%s/%s", base, map_name);
    if (read_file(path, map_buf, sizeof map_buf) != 0)
        return -1;
    snprintf(path, sizeof path, "%s/%s", base, list_name);
    if (read_file(path, list_buf, sizeof list_buf) != 0)
        return -1;
    int cnt = 0;
    unsigned long long m = parse_cpumask_hex(map_buf);
    unsigned long long l = parse_cpulist(list_buf, &cnt);
    if (m != l)
        return -2;
    *out_mask = m;
    return 0;
}


#if defined(__x86_64__)
struct cpuid_regs {
    unsigned int eax, ebx, ecx, edx;
};

static struct cpuid_regs do_cpuid(unsigned int leaf, unsigned int subleaf)
{
    struct cpuid_regs r;
    __asm__ volatile("cpuid"
                     : "=a"(r.eax), "=b"(r.ebx), "=c"(r.ecx), "=d"(r.edx)
                     : "a"(leaf), "c"(subleaf));
    return r;
}

static unsigned int cpuid_apic_id(unsigned int max_basic)
{
    if (max_basic >= 0x1fu) {
        struct cpuid_regs r = do_cpuid(0x1f, 0);
        if (r.ebx != 0)
            return r.edx;
    }
    if (max_basic >= 0x0bu) {
        struct cpuid_regs r = do_cpuid(0x0b, 0);
        if (r.ebx != 0)
            return r.edx;
    }
    return do_cpuid(1, 0).ebx >> 24;
}

static const char *cpuid_cache_type_str(unsigned int t)
{
    switch (t) {
    case 1: return "Data";
    case 2: return "Instruction";
    case 3: return "Unified";
    default: return "Unknown";
    }
}

struct cpuid_leaf_expect {
    int level;
    const char *type;
    unsigned int id_shift;
};

static void verify_x86_cpuid_cache_sharing(int ncpu)
{
    unsigned int max_basic = do_cpuid(0, 0).eax;
    if (max_basic < 4) {
        printf("  x86 CPUID leaf 4 absent (max_basic=0x%x); skipping leaf-4 cross-check\n",
               max_basic);
        return;
    }

    unsigned int apic_ids[MAX_CPUS];
    struct cpuid_leaf_expect exp[MAX_CPUS][MAX_LEAVES];
    int nexp[MAX_CPUS];
    memset(apic_ids, 0, sizeof apic_ids);
    memset(exp, 0, sizeof exp);
    memset(nexp, 0, sizeof nexp);

    cpu_set_t orig;
    CPU_ZERO(&orig);
    int have_orig = (sched_getaffinity(0, sizeof orig, &orig) == 0);

    for (int cpu = 0; cpu < ncpu; cpu++) {
        cpu_set_t pin;
        CPU_ZERO(&pin);
        CPU_SET(cpu, &pin);
        if (sched_setaffinity(0, sizeof pin, &pin) != 0) {
            CHECK(0, "sched_setaffinity pins to CPU for CPUID verification");
            if (have_orig)
                sched_setaffinity(0, sizeof orig, &orig);
            return;
        }
        apic_ids[cpu] = cpuid_apic_id(max_basic);
        for (unsigned int sub = 0; sub < MAX_LEAVES; sub++) {
            struct cpuid_regs r = do_cpuid(4, sub);
            unsigned int ctype = r.eax & 0x1fu;
            if (ctype == 0)
                break;
            unsigned int level = (r.eax >> 5) & 0x7u;
            unsigned int max_sharing = ((r.eax >> 14) & 0xfffu) + 1u;
            unsigned int shift = (max_sharing <= 1u) ? 0u : (unsigned int)(32 - __builtin_clz(max_sharing - 1u));
            int idx = nexp[cpu]++;
            exp[cpu][idx].level = (int)level;
            exp[cpu][idx].type = cpuid_cache_type_str(ctype);
            exp[cpu][idx].id_shift = shift;
        }
    }
    if (have_orig)
        sched_setaffinity(0, sizeof orig, &orig);

    int match_ok = 1;
    for (int cpu = 0; cpu < ncpu; cpu++) {
        if (g_nleaves[cpu] != nexp[cpu]) {
            printf("  CPUID LEAF COUNT MISMATCH cpu%d: sysfs=%d cpuid=%d\n",
                   cpu, g_nleaves[cpu], nexp[cpu]);
            match_ok = 0;
            continue;
        }
        for (int i = 0; i < nexp[cpu]; i++) {
            struct leaf *lf = &g_leaves[cpu][i];
            struct cpuid_leaf_expect *ex = &exp[cpu][i];
            unsigned long long want_mask = 0;
            unsigned int my_group = apic_ids[cpu] >> ex->id_shift;
            for (int other = 0; other < ncpu; other++) {
                if ((apic_ids[other] >> ex->id_shift) != my_group)
                    continue;
                for (int j = 0; j < nexp[other]; j++) {
                    if (exp[other][j].level == ex->level &&
                        strcmp(exp[other][j].type, ex->type) == 0) {
                        want_mask |= (1ULL << other);
                        break;
                    }
                }
            }
            if (lf->level != ex->level || strcmp(lf->type, ex->type) != 0 ||
                !lf->has_sharing || lf->shared_set != want_mask) {
                printf("  CPUID MISMATCH cpu%d/index%d: sysfs(L%ld %s mask=0x%llx) "
                       "cpuid(L%d %s shift=%u want=0x%llx)\n",
                       cpu, i, lf->level, lf->type, lf->shared_set,
                       ex->level, ex->type, ex->id_shift, want_mask);
                match_ok = 0;
            }
        }
    }
    CHECK(match_ok, "x86 sysfs cache leaves and shared_cpu_map match userspace CPUID.4");
}
#endif

int main(void)
{
    TEST_START("sysfs-cpu-topology (SMP)");
    enum arch a = detect_arch();

    char buf[128] = "";
    int ncpu = 0;
    unsigned long long online_set = 0;
    if (read_file("/sys/devices/system/cpu/online", buf, sizeof buf) == 0)
        online_set = parse_cpulist(buf, &ncpu);
    CHECK(ncpu >= 1 && ncpu <= MAX_CPUS, "at least one online CPU");
    printf("  online CPUs: %d (mask=0x%llx)\n", ncpu, online_set);

    char want_range[32];
    if (ncpu == 1)
        snprintf(want_range, sizeof want_range, "0");
    else
        snprintf(want_range, sizeof want_range, "0-%d", ncpu - 1);

    check_single_line_attr("/sys/devices/system/cpu/online", want_range);
    check_single_line_attr("/sys/devices/system/cpu/possible", want_range);
    check_single_line_attr("/sys/devices/system/cpu/present", want_range);
    check_single_line_attr("/sys/devices/system/node/node0/cpulist", want_range);

    int geom_ok = 1;
    int has_any_cache = 0;
    for (int cpu = 0; cpu < ncpu; cpu++) {
        char cdir[96], cache[128], msg[256];
        snprintf(cdir, sizeof cdir, "/sys/devices/system/cpu/cpu%d", cpu);
        snprintf(msg, sizeof msg, "cpu%d/ directory exists", cpu);
        CHECK(dir_exists(cdir), msg);

        snprintf(cache, sizeof cache, "%s/cache", cdir);
        if (a == ARCH_RISCV64) {
            snprintf(msg, sizeof msg, "riscv64 cpu%d/cache is absent", cpu);
            CHECK(!dir_exists(cache), msg);
            continue;
        }
        snprintf(msg, sizeof msg, "cpu%d/cache directory exists", cpu);
        CHECK(dir_exists(cache), msg);
        if (!dir_exists(cache))
            continue;
        has_any_cache = 1;

        for (int i = 0; i < MAX_LEAVES; i++) {
            char base[160], path[224], val[128];
            snprintf(base, sizeof base, "%s/index%d", cache, i);
            if (!dir_exists(base))
                break;
            struct leaf *lf = &g_leaves[cpu][i];
            lf->valid = 1;
            g_nleaves[cpu] = i + 1;

            snprintf(path, sizeof path, "%s/level", base);
            lf->level = (read_file(path, val, sizeof val) == 0) ? strtol(val, NULL, 10) : -1;
            snprintf(path, sizeof path, "%s/type", base);
            read_file(path, lf->type, sizeof lf->type);

            /* Geometry identity migrated from sysfs_carpet.c:
             * size == sets * line * ways * partition (when all attributes exist). */
            long size_k = -1, sets = -1, line = -1, ways = -1, part = 1;
            snprintf(path, sizeof path, "%s/size", base);
            if (read_file(path, val, sizeof val) == 0) {
                size_k = strtol(val, NULL, 10);
                lf->has_size = 1;
                lf->size_k = size_k;
            }
            snprintf(path, sizeof path, "%s/number_of_sets", base);
            if (read_file(path, val, sizeof val) == 0)
                sets = strtol(val, NULL, 10);
            snprintf(path, sizeof path, "%s/coherency_line_size", base);
            if (read_file(path, val, sizeof val) == 0)
                line = strtol(val, NULL, 10);
            snprintf(path, sizeof path, "%s/ways_of_associativity", base);
            if (read_file(path, val, sizeof val) == 0)
                ways = strtol(val, NULL, 10);
            snprintf(path, sizeof path, "%s/physical_line_partition", base);
            if (read_file(path, val, sizeof val) == 0)
                part = strtol(val, NULL, 10);
            if (size_k >= 0 && sets > 0 && line > 0 && ways > 0 && part > 0) {
                long computed_k = (sets * line * ways * part) / 1024;
                if (computed_k != size_k) {
                    printf("  GEOM MISMATCH cpu%d/index%d: size=%ldK != %ldK\n",
                           cpu, i, size_k, computed_k);
                    geom_ok = 0;
                }
            }

            char raw_map[128] = "", raw_list[128] = "";
            snprintf(path, sizeof path, "%s/shared_cpu_map", base);
            int rmap = read_file(path, raw_map, sizeof raw_map);
            snprintf(path, sizeof path, "%s/shared_cpu_list", base);
            int rlist = read_file(path, raw_list, sizeof raw_list);
            if (rmap == 0 && rlist == 0) {
                lf->has_sharing = 1;
                int cnt = 0;
                unsigned long long mset = parse_cpumask_hex(raw_map);
                unsigned long long lset = parse_cpulist(raw_list, &cnt);
                snprintf(msg, sizeof msg, "cpu%d/index%d shared_cpu_map == shared_cpu_list", cpu, i);
                CHECK(mset == lset, msg);
                lf->shared_set = lset;
                lf->shared_count = cnt;
                printf("  cpu%d/index%d: L%ld %s size=%ldK shared=%s\n",
                       cpu, i, lf->level, lf->type, size_k, raw_list);
            } else {
                lf->has_sharing = 0;
                CHECK(rmap != 0 && rlist != 0,
                      "shared_cpu_map and shared_cpu_list are both present or both absent");
                printf("  cpu%d/index%d: L%ld %s size=%ldK shared=<omitted>\n",
                       cpu, i, lf->level, lf->type, size_k);
            }
        }
    }

    if (a == ARCH_X86_64 || a == ARCH_AARCH64 || a == ARCH_LOONGARCH64) {
        int all_have_leaves = 1;
        for (int cpu = 0; cpu < ncpu; cpu++) {
            if (g_nleaves[cpu] <= 0)
                all_have_leaves = 0;
        }
        CHECK(all_have_leaves, "every online CPU exposes at least one cache leaf");
    }
    if (has_any_cache) {
        CHECK(geom_ok, "cache size == sets * line * ways * partition when attributes exist");

        int symmetric = 1;
        int owner_ok = 1;
        int arch_sharing_ok = 1;
        for (int cpu = 0; cpu < ncpu; cpu++) {
            for (int i = 0; i < g_nleaves[cpu]; i++) {
                struct leaf *lf = &g_leaves[cpu][i];
                if (!lf->valid)
                    continue;
                if (lf->has_sharing) {
                    if (!(lf->shared_set & (1ULL << cpu)))
                        owner_ok = 0;
                    for (int other = 0; other < ncpu; other++) {
                        if (!(lf->shared_set & (1ULL << other)))
                            continue;
                        int j = find_matching_leaf(other, lf->level, lf->type);
                        if (j < 0 || !g_leaves[other][j].has_sharing ||
                            g_leaves[other][j].shared_set != lf->shared_set) {
                            symmetric = 0;
                        }
                    }
                }
                if (a == ARCH_AARCH64) {
                    if (lf->level == 1) {
                        if (!lf->has_sharing || lf->shared_set != (1ULL << cpu))
                            arch_sharing_ok = 0;
                    } else if (lf->has_sharing) {
                        /* Without DT/PPTT sharing info, L2+ sharing must be omitted. */
                        arch_sharing_ok = 0;
                    }
                } else if (a == ARCH_LOONGARCH64 && lf->level == 1) {
                    if (!lf->has_sharing || lf->shared_set != (1ULL << cpu))
                        arch_sharing_ok = 0;
                }
            }
        }
        CHECK(owner_ok, "every present shared_cpu_list contains its owning CPU");
        CHECK(symmetric, "shared_cpu_map relation is symmetric with matching level/type");
        CHECK(arch_sharing_ok, "cache sharing respects architecture capability semantics");
    }

    /* Equivalence-class topology invariants valid on both QEMU and real boards. */
    int have_cluster = (a != ARCH_LOONGARCH64);
    int have_die = (a == ARCH_X86_64);
    int alias_ok = 1;
    int gating_ok = 1;
    int ids_ok = 1;

    for (int cpu = 0; cpu < ncpu; cpu++) {
        char base[160], path[224], v1[128] = "", v2[128] = "";
        snprintf(base, sizeof base, "/sys/devices/system/cpu/cpu%d/topology", cpu);
        struct topo *t = &g_topo[cpu];
        t->pkg = t->die = t->cluster = t->core = -1;

        unsigned long long pkg_m = 0, csib_m = 0, core_m = 0, tsib_m = 0;
        if (read_mask_and_list(base, "package_cpus", "package_cpus_list", &pkg_m) != 0 ||
            read_mask_and_list(base, "core_siblings", "core_siblings_list", &csib_m) != 0 ||
            pkg_m != csib_m) {
            alias_ok = 0;
        }
        if (read_mask_and_list(base, "core_cpus", "core_cpus_list", &core_m) != 0 ||
            read_mask_and_list(base, "thread_siblings", "thread_siblings_list", &tsib_m) != 0 ||
            core_m != tsib_m) {
            alias_ok = 0;
        }
        t->pkg_mask = pkg_m;
        t->core_mask = core_m;

        snprintf(path, sizeof path, "%s/physical_package_id", base);
        if (read_file(path, v1, sizeof v1) == 0)
            t->pkg = strtol(v1, NULL, 10);
        else
            ids_ok = 0;
        snprintf(path, sizeof path, "%s/core_id", base);
        if (read_file(path, v2, sizeof v2) == 0)
            t->core = strtol(v2, NULL, 10);
        else
            ids_ok = 0;

        if ((a == ARCH_X86_64 || a == ARCH_AARCH64) && (t->pkg < 0 || t->core < 0))
            ids_ok = 0;

        snprintf(path, sizeof path, "%s/cluster_id", base);
        int has_cluster_id = (read_file(path, v1, sizeof v1) == 0);
        if (have_cluster) {
            unsigned long long cm = 0;
            if (!has_cluster_id ||
                read_mask_and_list(base, "cluster_cpus", "cluster_cpus_list", &cm) != 0) {
                gating_ok = 0;
            } else {
                t->cluster = strtol(v1, NULL, 10);
                t->cluster_mask = cm;
            }
        } else if (has_cluster_id) {
            gating_ok = 0;
        }

        snprintf(path, sizeof path, "%s/die_id", base);
        int has_die_id = (read_file(path, v1, sizeof v1) == 0);
        if (have_die) {
            unsigned long long dm = 0;
            if (!has_die_id ||
                read_mask_and_list(base, "die_cpus", "die_cpus_list", &dm) != 0) {
                gating_ok = 0;
            } else {
                t->die = strtol(v1, NULL, 10);
                t->die_mask = dm;
            }
        } else if (has_die_id) {
            gating_ok = 0;
        }

        printf("  cpu%d: pkg=%ld core=%ld cluster=%ld die=%ld pkg_mask=0x%llx\n",
               cpu, t->pkg, t->core, t->cluster, t->die, t->pkg_mask);
    }

    int equiv_ok = 1;
    for (int i = 0; i < ncpu; i++) {
        unsigned long long self_bit = 1ULL << i;
        unsigned long long exp_pkg = self_bit;
        unsigned long long exp_core = self_bit;
        unsigned long long exp_cluster = self_bit;
        unsigned long long exp_die = self_bit;

        if (g_topo[i].pkg >= 0) {
            exp_pkg = 0;
            for (int j = 0; j < ncpu; j++) {
                if (g_topo[j].pkg == g_topo[i].pkg)
                    exp_pkg |= (1ULL << j);
            }
        }
        if (g_topo[i].pkg >= 0 && g_topo[i].core >= 0) {
            exp_core = 0;
            for (int j = 0; j < ncpu; j++) {
                if (g_topo[j].pkg == g_topo[i].pkg && g_topo[j].core == g_topo[i].core &&
                    (!have_cluster || g_topo[j].cluster == g_topo[i].cluster) &&
                    (!have_die || g_topo[j].die == g_topo[i].die)) {
                    exp_core |= (1ULL << j);
                }
            }
        }
        if (have_cluster && g_topo[i].pkg >= 0 && g_topo[i].cluster >= 0) {
            exp_cluster = 0;
            for (int j = 0; j < ncpu; j++) {
                if (g_topo[j].pkg == g_topo[i].pkg && g_topo[j].cluster == g_topo[i].cluster)
                    exp_cluster |= (1ULL << j);
            }
        }
        if (have_die && g_topo[i].pkg >= 0 && g_topo[i].die >= 0) {
            exp_die = 0;
            for (int j = 0; j < ncpu; j++) {
                if (g_topo[j].pkg == g_topo[i].pkg && g_topo[j].die == g_topo[i].die)
                    exp_die |= (1ULL << j);
            }
        }

        if (g_topo[i].pkg_mask != exp_pkg || g_topo[i].core_mask != exp_core ||
            (have_cluster && g_topo[i].cluster_mask != exp_cluster) ||
            (have_die && g_topo[i].die_mask != exp_die)) {
            printf("  EQUIV MISMATCH cpu%d: pkg=0x%llx(exp 0x%llx) core=0x%llx(exp 0x%llx) "
                   "cluster=0x%llx(exp 0x%llx) die=0x%llx(exp 0x%llx)\n",
                   i, g_topo[i].pkg_mask, exp_pkg, g_topo[i].core_mask, exp_core,
                   g_topo[i].cluster_mask, exp_cluster, g_topo[i].die_mask, exp_die);
            equiv_ok = 0;
        }
    }

    CHECK(alias_ok, "core_siblings == package_cpus, core_cpus == thread_siblings, masks == lists");
    CHECK(gating_ok, "cluster_*/die_* architecture gating matches Linux");
    CHECK(ids_ok, "topology IDs are present and non-negative on hardware-topology arches");
    CHECK(equiv_ok, "topology masks match exact ID equivalence classes (self-only when unknown)");

#if defined(__x86_64__)
    if (a == ARCH_X86_64)
        verify_x86_cpuid_cache_sharing(ncpu);
#endif

    TEST_DONE();
}
