#define _GNU_SOURCE
#include <ctype.h>
#include <dlfcn.h>
#include <errno.h>
#include <locale.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <wchar.h>

static void require(int cond, const char *msg) {
    if (!cond) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
        exit(1);
    }
}

typedef int (*ctor_count_fn)(void);
typedef int (*add_fn)(int, int);
typedef int (*tls_bump_fn)(int);

static __thread int main_tls_init = 0x1234;
static __thread int main_tls_zero;

static pthread_once_t once_ctrl = PTHREAD_ONCE_INIT;
static pthread_mutex_t count_mu = PTHREAD_MUTEX_INITIALIZER;
static int once_runs = 0;
static pthread_mutex_t sum_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ready_cv = PTHREAD_COND_INITIALIZER;
static int ready_threads = 0;
static int shared_sum = 0;

static pthread_key_t tls_key;
static int tls_dtor_calls = 0;

static volatile sig_atomic_t usr1_seen = 0;
static volatile sig_atomic_t usr1_signo = 0;
static volatile sig_atomic_t usr1_pipe_wr = -1;
static volatile sig_atomic_t usr2_seen = 0;
static __thread volatile sig_atomic_t thread_usr2_seen = 0;
static pthread_mutex_t usr2_ready_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t usr2_ready_cv = PTHREAD_COND_INITIALIZER;
static int usr2_ready = 0;

static void once_init_fn(void) {
    pthread_mutex_lock(&count_mu);
    once_runs++;
    pthread_mutex_unlock(&count_mu);
}

static void tls_key_dtor(void *ptr) {
    if (ptr != NULL) {
        pthread_mutex_lock(&count_mu);
        tls_dtor_calls++;
        pthread_mutex_unlock(&count_mu);
    }
}

static void usr1_handler(int sig, siginfo_t *info, void *ucontext) {
    (void)ucontext;
    volatile char stack_probe = 0;
    uintptr_t sp_addr = (uintptr_t)&stack_probe;
    int fd = usr1_pipe_wr;
    if (fd >= 0) {
        ssize_t n = write(fd, &sp_addr, sizeof(sp_addr));
        (void)n;
    }
    usr1_seen = 1;
    usr1_signo = info ? info->si_signo : sig;
}

static void usr2_handler(int sig) {
    (void)sig;
    thread_usr2_seen = 1;
    usr2_seen = 1;
}

struct worker_arg {
    int id;
    tls_bump_fn plug_tls_bump;
    add_fn plug_add;
};

static void *worker_main(void *arg) {
    struct worker_arg *w = (struct worker_arg *)arg;
    require(pthread_once(&once_ctrl, once_init_fn) == 0, "pthread_once in worker");

    /* Verify per-thread .tdata and .tbss isolation in main executable. */
    require(main_tls_init == 0x1234, "worker initial .tdata TLS value");
    require(main_tls_zero == 0, "worker initial .tbss TLS value");
    main_tls_init += w->id;
    main_tls_zero = w->id * 10;

    /* Verify dynamic-module TLS isolation via dlopen'd shared library. */
    int v1 = w->plug_tls_bump(w->id);
    int v2 = w->plug_tls_bump(5);
    require(v1 == 100 + w->id && v2 == 105 + w->id, "dlopen dynamic TLS per-thread isolation");
    require(w->plug_add(w->id, 10) == w->id + 10, "concurrent call into dlopen'd library");

    /* Verify pthread_key_t + thread-exit destructor. */
    require(pthread_setspecific(tls_key, (void *)(uintptr_t)(w->id + 1)) == 0,
            "pthread_setspecific in worker");
    require((uintptr_t)pthread_getspecific(tls_key) == (uintptr_t)(w->id + 1),
            "pthread_getspecific in worker");

    /* Contended mutex + condvar rendezvous. */
    require(pthread_mutex_lock(&sum_mu) == 0, "lock sum_mu");
    for (int i = 0; i < 250; i++) {
        shared_sum += 1;
    }
    ready_threads++;
    if (ready_threads == 4) {
        require(pthread_cond_broadcast(&ready_cv) == 0, "cond broadcast");
    } else {
        while (ready_threads < 4) {
            require(pthread_cond_wait(&ready_cv, &sum_mu) == 0, "cond wait");
        }
    }
    require(pthread_mutex_unlock(&sum_mu) == 0, "unlock sum_mu");

    /* Re-check TLS after synchronization barrier. */
    require(main_tls_init == 0x1234 + w->id, "worker .tdata TLS preserved across wait");
    require(main_tls_zero == w->id * 10, "worker .tbss TLS preserved across wait");
    return (void *)(uintptr_t)(w->id * 7);
}

static void *sig_worker_main(void *arg) {
    (void)arg;
    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in worker");
    usr2_ready = 1;
    require(pthread_cond_signal(&usr2_ready_cv) == 0, "signal usr2_ready_cv");
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in worker");
    while (!usr2_seen) {
        usleep(1000);
    }
    require(thread_usr2_seen == 1, "SIGUSR2 delivered to worker thread");
    return NULL;
}

static void test_dlopen_tls_threads(void) {
    dlerror();
    void *bad = dlopen("/usr/lib/nonexistent-dynplug.so", RTLD_NOW);
    require(bad == NULL && dlerror() != NULL, "dlopen missing library returns NULL with dlerror");

    void *handle = dlopen("/usr/lib/libdynplug.so", RTLD_NOW | RTLD_LOCAL);
    require(handle != NULL, "dlopen /usr/lib/libdynplug.so");

    dlerror();
    void *missing_sym = dlsym(handle, "dynplug_does_not_exist");
    require(missing_sym == NULL && dlerror() != NULL, "dlsym missing symbol sets dlerror");

    ctor_count_fn get_ctor = (ctor_count_fn)dlsym(handle, "dynplug_ctor_count");
    add_fn plug_add = (add_fn)dlsym(handle, "dynplug_add");
    tls_bump_fn plug_tls = (tls_bump_fn)dlsym(handle, "dynplug_tls_bump");
    require(get_ctor != NULL && plug_add != NULL && plug_tls != NULL,
            "dlsym resolves all plugin symbols");

    require(get_ctor() == 1, "shared library constructor ran once");
    require(plug_add(19, 23) == 42, "dlopen'd function returns expected sum");
    require(plug_tls(7) == 107 && plug_tls(3) == 110, "main thread dynamic TLS bump");

    require(pthread_key_create(&tls_key, tls_key_dtor) == 0, "pthread_key_create");

    pthread_t threads[4];
    struct worker_arg args[4];
    for (int i = 0; i < 4; i++) {
        args[i].id = i + 1;
        args[i].plug_tls_bump = plug_tls;
        args[i].plug_add = plug_add;
        require(pthread_create(&threads[i], NULL, worker_main, &args[i]) == 0,
                "pthread_create worker");
    }
    for (int i = 0; i < 4; i++) {
        void *ret = NULL;
        require(pthread_join(threads[i], &ret) == 0, "pthread_join worker");
        require((uintptr_t)ret == (uintptr_t)((i + 1) * 7), "worker return value");
    }

    require(once_runs == 1, "pthread_once executed exactly once");
    require(shared_sum == 1000, "mutex-protected shared sum equals 1000");
    require(tls_dtor_calls == 4, "pthread_key destructor ran for all 4 workers");
    require(main_tls_init == 0x1234 && main_tls_zero == 0, "main thread TLS untouched by workers");
    require(plug_tls(0) == 110, "main thread dynamic TLS untouched by workers");

    require(pthread_key_delete(tls_key) == 0, "pthread_key_delete");
    require(dlclose(handle) == 0, "dlclose /usr/lib/libdynplug.so");
    printf("dlopen/TLS/threads test OK\n");
}

static void test_signals(void) {
    int usr1_pipe[2] = {-1, -1};
    require(pipe(usr1_pipe) == 0, "pipe for SIGUSR1 stack probe");
    usr1_pipe_wr = usr1_pipe[1];

    stack_t alt = {0};
    alt.ss_sp = malloc(SIGSTKSZ);
    require(alt.ss_sp != NULL, "malloc sigaltstack");
    alt.ss_size = SIGSTKSZ;
    alt.ss_flags = 0;
    require(sigaltstack(&alt, NULL) == 0, "sigaltstack");

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = usr1_handler;
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&sa.sa_mask);
    require(sigaction(SIGUSR1, &sa, NULL) == 0, "sigaction SIGUSR1");

    sigset_t mask, pending;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    require(sigprocmask(SIG_BLOCK, &mask, NULL) == 0, "block SIGUSR1");
    require(kill(getpid(), SIGUSR1) == 0, "raise SIGUSR1 while blocked");
    require(usr1_seen == 0, "blocked SIGUSR1 not delivered yet");
    sigemptyset(&pending);
    require(sigpending(&pending) == 0 && sigismember(&pending, SIGUSR1) == 1,
            "blocked SIGUSR1 appears in sigpending");
    require(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0, "unblock SIGUSR1");
    require(usr1_seen == 1 && usr1_signo == SIGUSR1, "unblocked SIGUSR1 delivered with siginfo");
    uintptr_t usr1_sp_addr = 0;
    require(read(usr1_pipe[0], &usr1_sp_addr, sizeof(usr1_sp_addr)) == (ssize_t)sizeof(usr1_sp_addr),
            "read SIGUSR1 handler stack probe address");
    uintptr_t alt_lo = (uintptr_t)alt.ss_sp;
    uintptr_t alt_hi = alt_lo + alt.ss_size;
    require(usr1_sp_addr >= alt_lo && usr1_sp_addr < alt_hi,
            "SIGUSR1 handler executed on alternate signal stack");
    usr1_pipe_wr = -1;
    require(close(usr1_pipe[0]) == 0 && close(usr1_pipe[1]) == 0, "close SIGUSR1 stack probe pipe");

    struct sigaction sa2;
    memset(&sa2, 0, sizeof(sa2));
    sa2.sa_handler = usr2_handler;
    sigemptyset(&sa2.sa_mask);
    require(sigaction(SIGUSR2, &sa2, NULL) == 0, "sigaction SIGUSR2");

    pthread_t sig_thr;
    require(pthread_create(&sig_thr, NULL, sig_worker_main, NULL) == 0,
            "pthread_create signal worker");
    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in main");
    while (!usr2_ready) {
        require(pthread_cond_wait(&usr2_ready_cv, &usr2_ready_mu) == 0,
                "wait usr2_ready_cv");
    }
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in main");
    require(pthread_kill(sig_thr, SIGUSR2) == 0, "pthread_kill SIGUSR2");
    require(pthread_join(sig_thr, NULL) == 0, "pthread_join signal worker");
    require(usr2_seen == 1 && thread_usr2_seen == 0,
            "SIGUSR2 delivered to target worker thread, not main thread");

    stack_t disable = {0};
    disable.ss_flags = SS_DISABLE;
    require(sigaltstack(&disable, NULL) == 0, "disable sigaltstack");
    free(alt.ss_sp);
    printf("signals test OK\n");
}

static void test_locale(void) {
    const char *loc = setlocale(LC_ALL, "C");
    require(loc != NULL, "setlocale(LC_ALL, C)");
    struct lconv *lc = localeconv();
    require(lc != NULL && lc->decimal_point != NULL && strcmp(lc->decimal_point, ".") == 0,
            "C locale decimal_point is '.'");
    require(strcoll("alpha", "beta") < 0, "strcoll ordering in C locale");
    require(toupper('a') == 'A' && tolower('Z') == 'z', "ctype case conversion");

    const char *utf8 = setlocale(LC_CTYPE, "C.UTF-8");
    require(utf8 != NULL, "setlocale(LC_CTYPE, C.UTF-8)");

    /* UTF-8 bytes for U+4F60 ('你') and U+597D ('好'). */
    const char utf8_src[] = "\xe4\xbd\xa0\xe5\xa5\xbd";
    mbstate_t st;
    memset(&st, 0, sizeof(st));
    wchar_t wc1 = 0, wc2 = 0;
    size_t n1 = mbrtowc(&wc1, utf8_src, 3, &st);
    size_t n2 = mbrtowc(&wc2, utf8_src + 3, 3, &st);
    require(n1 == 3 && wc1 == 0x4F60, "mbrtowc decodes U+4F60 in C.UTF-8");
    require(n2 == 3 && wc2 == 0x597D, "mbrtowc decodes U+597D in C.UTF-8");

    char out[8] = {0};
    memset(&st, 0, sizeof(st));
    size_t m1 = wcrtomb(out, wc1, &st);
    require(m1 == 3 && memcmp(out, "\xe4\xbd\xa0", 3) == 0, "wcrtomb round-trip in C.UTF-8");
    printf("locale test OK\n");
}

int main(void) {
    printf("dynamic musl test OK\n");
    test_dlopen_tls_threads();
    test_signals();
    test_locale();
    return 0;
}
