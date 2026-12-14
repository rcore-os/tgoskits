#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef DYNPLUG_PATH
#define DYNPLUG_PATH "/usr/lib/libdynplug.so"
#endif

#ifndef EXPECT_DLCLOSE_DTOR
#define EXPECT_DLCLOSE_DTOR 0
#endif

static void require(int cond, const char *msg) {
    if (!cond) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
        exit(1);
    }
}

typedef int (*ctor_count_fn)(void);
typedef void (*set_dtor_flag_fn)(int *);
typedef int (*add_fn)(int, int);
typedef int (*tls_bump_fn)(int);

static __thread int main_tls_init = 0x1234;
static __thread int main_tls_zero;

static pthread_once_t once_ctrl = PTHREAD_ONCE_INIT;
static pthread_mutex_t count_mu = PTHREAD_MUTEX_INITIALIZER;
static int once_runs = 0;
static int tls_dtor_calls = 0;

static pthread_mutex_t sum_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ready_cv = PTHREAD_COND_INITIALIZER;
static int ready_threads = 0;
static int shared_sum = 0;

static pthread_key_t tls_key;

static void once_init_fn(void) {
    require(pthread_mutex_lock(&count_mu) == 0, "lock count_mu in once_init_fn");
    once_runs++;
    require(pthread_mutex_unlock(&count_mu) == 0, "unlock count_mu in once_init_fn");
}

static void tls_key_dtor(void *ptr) {
    if (ptr != NULL) {
        require(pthread_mutex_lock(&count_mu) == 0, "lock count_mu in tls_key_dtor");
        tls_dtor_calls++;
        require(pthread_mutex_unlock(&count_mu) == 0, "unlock count_mu in tls_key_dtor");
    }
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

int main(void) {
    const char *plug_path = getenv("STARRY_DYNPLUG_PATH");
    if (plug_path == NULL || plug_path[0] == '\0') {
        plug_path = DYNPLUG_PATH;
    }

    dlerror();
    void *bad = dlopen("/usr/lib/nonexistent-dynplug.so", RTLD_NOW);
    require(bad == NULL && dlerror() != NULL, "dlopen missing library returns NULL with dlerror");

    void *handle = dlopen(plug_path, RTLD_NOW | RTLD_LOCAL);
    require(handle != NULL, "dlopen shared plugin library");

    dlerror();
    void *missing_sym = dlsym(handle, "dynplug_does_not_exist");
    require(missing_sym == NULL && dlerror() != NULL, "dlsym missing symbol sets dlerror");

    ctor_count_fn get_ctor = (ctor_count_fn)dlsym(handle, "dynplug_ctor_count");
    set_dtor_flag_fn set_dtor = (set_dtor_flag_fn)dlsym(handle, "dynplug_set_dtor_flag");
    add_fn plug_add = (add_fn)dlsym(handle, "dynplug_add");
    tls_bump_fn plug_tls = (tls_bump_fn)dlsym(handle, "dynplug_tls_bump");
    require(get_ctor != NULL && set_dtor != NULL && plug_add != NULL && plug_tls != NULL,
            "dlsym resolves all plugin symbols");

    int dtor_ran = 0;
    set_dtor(&dtor_ran);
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
    require(dlclose(handle) == 0, "dlclose shared plugin library");
#if EXPECT_DLCLOSE_DTOR
    require(dtor_ran == 1, "dlclose ran shared library destructor");
#endif
    printf("dlopen/TLS/threads test OK\n");
    return 0;
}
