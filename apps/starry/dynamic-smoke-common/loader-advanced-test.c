#define _GNU_SOURCE
#include <dlfcn.h>
#include <elf.h>
#include <errno.h>
#include <link.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define FAIL(fmt, ...)                                              \
    do {                                                            \
        fprintf(stderr, "FAIL: " fmt "\n", ##__VA_ARGS__);          \
        return 1;                                                   \
    } while (0)

typedef int (*int_fn)(void);
typedef int (*int_int_fn)(int);
typedef const char *(*str_fn)(void);
typedef void (*void_fn)(void);
typedef void (*record_fn)(const char *);

static record_fn g_record_atfork = NULL;

/* Exported from the main executable for dlopen(NULL, RTLD_NOW) check. */
int host_exported_symbol(int v)
{
    return v * 3 + 1;
}

static void host_prepare(void)
{
    if (g_record_atfork) g_record_atfork("H_PREP;");
}

static void host_parent(void)
{
    if (g_record_atfork) g_record_atfork("H_PAR;");
}

static void host_child(void)
{
    if (g_record_atfork) g_record_atfork("H_CHD;");
}

struct phdr_seen {
    int index;
    int main_ok;
    int libc_ok;
    int chain_a_ok;
    int chain_b_ok;
    int bad_load;
};

static int phdr_cb(struct dl_phdr_info *info, size_t size, void *data)
{
    (void)size;
    struct phdr_seen *seen = (struct phdr_seen *)data;
    int idx = seen->index++;
    int has_load = 0;
    for (int i = 0; i < info->dlpi_phnum; ++i) {
        if (info->dlpi_phdr[i].p_type == PT_LOAD) {
            has_load = 1;
            break;
        }
    }
    if (!has_load) {
        seen->bad_load = 1;
    }
    const char *name = info->dlpi_name ? info->dlpi_name : "";
    if (idx == 0 && (name[0] == '\0' || strstr(name, "loader-advanced-test"))) {
        seen->main_ok = 1;
    } else if (strstr(name, "libc.so") || strstr(name, "libc.musl") || strstr(name, "ld-musl")) {
        seen->libc_ok = 1;
    } else if (strstr(name, "libchain_a.so")) {
        seen->chain_a_ok = 1;
    } else if (strstr(name, "libchain_b.so")) {
        seen->chain_b_ok = 1;
    }
    return 0;
}

static int run_preload_check(void)
{
    const char *probe = getenv("STARRY_PRELOAD_PROBE");
    if (!probe || strcmp(probe, "hooked-val") != 0) {
        FAIL("LD_PRELOAD + RTLD_NEXT expected 'hooked-val', got '%s'",
             probe ? probe : "(null)");
    }
    const char *pass = getenv("STARRY_PRELOAD_PASSTHROUGH");
    if (!pass || strcmp(pass, "keep-me") != 0) {
        FAIL("LD_PRELOAD passthrough expected 'keep-me', got '%s'",
             pass ? pass : "(null)");
    }
    printf("PASS: LD_PRELOAD + dlsym(RTLD_NEXT) interposition\n");
    return 0;
}

int main(int argc, char **argv)
{
    if (argc >= 2 && strcmp(argv[1], "--preload-check") == 0) {
        return run_preload_check();
    }

#ifndef ADV_LIB_DIR_DEFAULT
#define ADV_LIB_DIR_DEFAULT "/usr/lib/glibc-adv"
#endif

    const char *lib_dir = getenv("ADV_LIB_DIR");
    if (!lib_dir || !lib_dir[0]) {
        lib_dir = ADV_LIB_DIR_DEFAULT;
    }

    char path_a[512];
    char path_b[512];
    char path_missing[512];
    char path_nodelete[512];
    snprintf(path_a, sizeof(path_a), "%s/libchain_a.so", lib_dir);
    snprintf(path_b, sizeof(path_b), "%s/libchain_b.so", lib_dir);
    snprintf(path_missing, sizeof(path_missing), "%s/libmissing_sym.so", lib_dir);
    snprintf(path_nodelete, sizeof(path_nodelete), "%s/libnodelete.so", lib_dir);

    /* 1. dlopen(NULL, RTLD_NOW) + --export-dynamic */
    void *self_h = dlopen(NULL, RTLD_NOW);
    if (!self_h) {
        FAIL("dlopen(NULL) failed: %s", dlerror());
    }
    int_int_fn self_fn = (int_int_fn)dlsym(self_h, "host_exported_symbol");
    if (!self_fn || self_fn(10) != 31) {
        FAIL("dlsym(dlopen(NULL), host_exported_symbol) failed");
    }
    dlclose(self_h);
    printf("PASS: dlopen(NULL) + exported host symbol\n");

    /* 2. RTLD_NOW rejects library with unresolved symbol */
    dlerror();
    void *bad_h = dlopen(path_missing, RTLD_NOW);
    if (bad_h != NULL) {
        dlclose(bad_h);
        FAIL("dlopen(libmissing_sym.so, RTLD_NOW) unexpectedly succeeded");
    }
    const char *err = dlerror();
    if (!err || !err[0]) {
        FAIL("dlopen(libmissing_sym.so, RTLD_NOW) produced empty dlerror");
    }
    printf("PASS: RTLD_NOW rejects unresolved symbol\n");

    /* 3. RTLD_NOLOAD returns NULL before library is loaded */
    dlerror();
    if (dlopen(path_a, RTLD_NOW | RTLD_NOLOAD) != NULL) {
        FAIL("RTLD_NOLOAD unexpectedly succeeded before load");
    }

    /* 4. Multi-level dependency (libchain_a -> libchain_b via $ORIGIN RUNPATH) + RTLD_LOCAL */
    void *ha = dlopen(path_a, RTLD_NOW | RTLD_LOCAL);
    if (!ha) {
        FAIL("dlopen(%s, RTLD_NOW|RTLD_LOCAL) failed: %s", path_a, dlerror());
    }
    int_int_fn compute_fn = (int_int_fn)dlsym(ha, "chain_a_compute");
    if (!compute_fn || compute_fn(23) != 42) {
        FAIL("chain_a_compute(23) expected 42");
    }

    /* Verify init order: dependency B constructor ran before dependent A constructor */
    void *hb_noload = dlopen(path_b, RTLD_NOW | RTLD_NOLOAD);
    if (!hb_noload) {
        FAIL("RTLD_NOLOAD for transitive dependency libchain_b.so failed: %s", dlerror());
    }
    str_fn get_init_log = (str_fn)dlsym(hb_noload, "chain_b_get_init_log");
    if (!get_init_log || strcmp(get_init_log(), "B_INIT;A_INIT;") != 0) {
        FAIL("constructor order expected 'B_INIT;A_INIT;', got '%s'",
             get_init_log ? get_init_log() : "(null)");
    }
    printf("PASS: $ORIGIN RUNPATH multi-level .so + constructor order (%s)\n", get_init_log());

    /* 5. RTLD_LOCAL isolation, then RTLD_NOLOAD | RTLD_GLOBAL promotion */
    if (dlsym(RTLD_DEFAULT, "chain_a_compute") != NULL) {
        FAIL("RTLD_LOCAL symbol leaked into RTLD_DEFAULT");
    }
    void *ha_global = dlopen(path_a, RTLD_NOW | RTLD_NOLOAD | RTLD_GLOBAL);
    if (!ha_global) {
        FAIL("RTLD_NOLOAD|RTLD_GLOBAL promotion failed: %s", dlerror());
    }
    if (dlsym(RTLD_DEFAULT, "chain_a_compute") == NULL) {
        FAIL("RTLD_GLOBAL promotion did not expose chain_a_compute in RTLD_DEFAULT");
    }
    dlclose(ha_global);
    printf("PASS: RTLD_LOCAL isolation + RTLD_NOLOAD|RTLD_GLOBAL promotion\n");

    /* 6. RTLD_NODELETE keeps a standalone library alive with zero remaining references */
    dlerror();
    if (dlopen(path_nodelete, RTLD_NOW | RTLD_NOLOAD) != NULL) {
        FAIL("libnodelete.so unexpectedly loaded before RTLD_NODELETE check");
    }
#ifdef __GLIBC__
    /* Negative control: without RTLD_NODELETE, closing the only handle unloads the library. */
    void *h_plain = dlopen(path_nodelete, RTLD_NOW | RTLD_LOCAL);
    if (!h_plain) {
        FAIL("dlopen(libnodelete.so, RTLD_NOW|RTLD_LOCAL) failed: %s", dlerror());
    }
    int_int_fn plain_bump = (int_int_fn)dlsym(h_plain, "nodelete_bump");
    if (!plain_bump || plain_bump(7) != 7) {
        FAIL("nodelete_bump(7) on plain load failed");
    }
    if (dlclose(h_plain) != 0) {
        FAIL("dlclose(plain libnodelete.so) failed: %s", dlerror());
    }
    dlerror();
    if (dlopen(path_nodelete, RTLD_NOW | RTLD_NOLOAD) != NULL) {
        FAIL("plain libnodelete.so stayed resident after closing its sole handle");
    }
#endif
    void *h_nd = dlopen(path_nodelete, RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE);
    if (!h_nd) {
        FAIL("dlopen(libnodelete.so, RTLD_NODELETE) failed: %s", dlerror());
    }
    int_int_fn nd_bump = (int_int_fn)dlsym(h_nd, "nodelete_bump");
    int_fn nd_get = (int_fn)dlsym(h_nd, "nodelete_get");
    if (!nd_bump || !nd_get || nd_bump(42) != 42) {
        FAIL("nodelete_bump(42) failed");
    }
    if (dlclose(h_nd) != 0) {
        FAIL("dlclose(RTLD_NODELETE libnodelete.so) failed: %s", dlerror());
    }
    void *h_nd_reopen = dlopen(path_nodelete, RTLD_NOW | RTLD_NOLOAD);
    if (!h_nd_reopen) {
        FAIL("RTLD_NODELETE library disappeared after closing its sole handle");
    }
    int_fn nd_get_again = (int_fn)dlsym(h_nd_reopen, "nodelete_get");
    if (!nd_get_again || nd_get_again() != 42) {
        FAIL("RTLD_NODELETE state did not persist (expected 42)");
    }
    dlclose(h_nd_reopen);
    printf("PASS: RTLD_NODELETE persistence across dlclose\n");

    /* 7. dladdr() symbol & object introspection */
    Dl_info dli;
    memset(&dli, 0, sizeof(dli));
    if (dladdr((void *)compute_fn, &dli) == 0 || !dli.dli_fname || !dli.dli_sname) {
        FAIL("dladdr(chain_a_compute) failed");
    }
    if (!strstr(dli.dli_fname, "libchain_a.so")
        || strcmp(dli.dli_sname, "chain_a_compute") != 0) {
        FAIL("dladdr mismatch: fname='%s' sname='%s'", dli.dli_fname, dli.dli_sname);
    }
    printf("PASS: dladdr (%s -> %s)\n", dli.dli_fname, dli.dli_sname);

    /* 8. dl_iterate_phdr() enumerates main + libc + libchain_a + libchain_b */
    struct phdr_seen seen;
    memset(&seen, 0, sizeof(seen));
    dl_iterate_phdr(phdr_cb, &seen);
    if (!seen.main_ok || !seen.libc_ok || !seen.chain_a_ok || !seen.chain_b_ok || seen.bad_load) {
        FAIL("dl_iterate_phdr incomplete: main=%d libc=%d a=%d b=%d bad_load=%d",
             seen.main_ok, seen.libc_ok, seen.chain_a_ok, seen.chain_b_ok, seen.bad_load);
    }
    printf("PASS: dl_iterate_phdr enumerated main + libc + libchain_a + libchain_b\n");

    /* 9. pthread_atfork() ordering across main + .so + post-fork dynamic calls */
    void_fn reset_atfork = (void_fn)dlsym(hb_noload, "chain_b_reset_atfork_log");
    g_record_atfork = (record_fn)dlsym(hb_noload, "chain_b_record_atfork");
    str_fn get_atfork = (str_fn)dlsym(hb_noload, "chain_b_get_atfork_log");
    int_fn reg_b = (int_fn)dlsym(hb_noload, "chain_b_register_atfork");
    int_fn reg_a = (int_fn)dlsym(ha, "chain_a_register_atfork");
    if (!reset_atfork || !g_record_atfork || !get_atfork || !reg_b || !reg_a) {
        FAIL("missing atfork symbols in shared libraries");
    }
    if (pthread_atfork(host_prepare, host_parent, host_child) != 0
        || reg_b() != 0 || reg_a() != 0) {
        FAIL("pthread_atfork registration failed");
    }
    reset_atfork();

    int pfd[2];
    if (pipe(pfd) != 0) {
        FAIL("pipe failed: %s", strerror(errno));
    }
    fflush(NULL);
    pid_t pid = fork();
    if (pid < 0) {
        FAIL("fork failed: %s", strerror(errno));
    }
    if (pid == 0) {
        close(pfd[0]);
        /* Child verifies post-fork .so call & dlopen do not deadlock. */
        int v = compute_fn(100);
        void *ch = dlopen(path_a, RTLD_NOW | RTLD_NOLOAD);
        char msg[256];
        int n = snprintf(msg, sizeof(msg), "%s|%d|%d", get_atfork(), v, ch != NULL ? 1 : 0);
        if (ch) dlclose(ch);
        if (n > 0) {
            ssize_t w = write(pfd[1], msg, (size_t)n);
            (void)w;
        }
        close(pfd[1]);
        _exit(0);
    }
    close(pfd[1]);
    char child_buf[256] = {0};
    ssize_t nr = read(pfd[0], child_buf, sizeof(child_buf) - 1);
    close(pfd[0]);
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        FAIL("atfork child exited abnormally");
    }
    if (nr <= 0) {
        FAIL("empty atfork child report");
    }
    const char *expected_parent = "A_PREP;B_PREP;H_PREP;H_PAR;B_PAR;A_PAR;";
    const char *expected_child = "A_PREP;B_PREP;H_PREP;H_CHD;B_CHD;A_CHD;|119|1";
    if (strcmp(get_atfork(), expected_parent) != 0) {
        FAIL("atfork parent order mismatch: got '%s' expected '%s'",
             get_atfork(), expected_parent);
    }
    if (strcmp(child_buf, expected_child) != 0) {
        FAIL("atfork child mismatch: got '%s' expected '%s'",
             child_buf, expected_child);
    }
    printf("PASS: pthread_atfork ordering + post-fork .so/dlopen calls\n");

    dlclose(hb_noload);
    dlclose(ha);
    printf("LOADER_ADVANCED_TEST_OK\n");
    return 0;
}
